use std::{
    borrow::Cow,
    fmt::Display,
    io::{self},
    process::Stdio,
    sync::{
        atomic::{AtomicBool, AtomicU64},
        Arc,
    },
    time::Duration,
};

use arc_swap::ArcSwap;
use crossterm::{cursor, style, terminal::WindowSize, QueueableCommand};
use futures_util::{future, SinkExt, StreamExt};
use ratatui::layout::Position;
use serde::{Deserialize, Serialize};
use serde_json::json;
use slab::Slab;
#[cfg(windows)]
use tokio::net::windows::named_pipe::ClientOptions;
#[cfg(unix)]
use tokio::net::UnixSocket;
use tokio::{
    process::Command,
    sync::Notify,
    sync::{mpsc::Sender, oneshot},
    time,
};
use tokio_util::{
    bytes::BytesMut,
    codec::{Decoder, Encoder, Framed, FramedRead, LinesCodec, LinesCodecError},
};
#[cfg(windows)]
use windows_sys::Win32::Foundation::ERROR_PIPE_BUSY;
use yoke::{Yoke, Yokeable};

#[derive(Debug, Deserialize, Yokeable)]
#[serde(rename_all = "kebab-case", tag = "event")]
#[allow(unused)]
pub enum MpvResponse<'a> {
    StartFile {
        playlist_entry_id: u32,
    },
    EndFile {
        reason: EofReason,
        playlist_entry_id: u32,
        file_error: Option<Cow<'a, str>>,
        playlist_insert_id: Option<u32>,
        playlist_insert_num_entries: Option<u32>,
    },
    FileLoaded,
    Seek,
    PlaybackRestart,
    Shutdown,
    LogMessage {
        prefix: Cow<'a, str>,
        level: Cow<'a, str>,
        text: Cow<'a, str>,
    },
    Hook {
        hook_id: u32,
    },
    CommandReply {
        result: serde_json::Value,
    },
    VideoReconfig,
    AudioReconfig,
    PropertyChange {
        name: Cow<'a, str>,
        data: serde_json::Value,
    },
    #[serde(untagged)]
    Response {
        request_id: Option<usize>,
        error: Cow<'a, str>,
        #[serde(default)]
        data: serde_json::Value,
    },
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EofReason {
    Eof,
    Stop,
    Quit,
    Error,
    Redirect,
    Unknown,
}

#[derive(Debug, Serialize)]
pub struct MpvCommand {
    command: Vec<serde_json::Value>,
    request_id: usize,
}

pub struct MpvIpcCodec(LinesCodec);

pub type MpvEvent = Yoke<MpvResponse<'static>, String>;

impl Decoder for MpvIpcCodec {
    type Item = MpvEvent;
    type Error = LinesCodecError;

    fn decode(&mut self, src: &mut BytesMut) -> Result<Option<Self::Item>, Self::Error> {
        let Some(result) = self.0.decode(src)? else {
            return Ok(None);
        };

        Ok(Yoke::try_attach_to_cart(result, |c| serde_json::from_str(c)).ok())
    }
}

impl Encoder<MpvCommand> for MpvIpcCodec {
    type Error = LinesCodecError;

    fn encode(&mut self, item: MpvCommand, dst: &mut BytesMut) -> Result<(), Self::Error> {
        self.0.encode(serde_json::to_string(&item).unwrap(), dst)
    }
}

#[derive(Default)]
pub struct MpvStdoutCodec {
    begin_code_found: bool,
}

impl Decoder for MpvStdoutCodec {
    type Item = BytesMut;
    type Error = io::Error;

    fn decode(&mut self, src: &mut BytesMut) -> Result<Option<Self::Item>, Self::Error> {
        if !self.begin_code_found {
            let Some(begin_code) = memchr::memmem::find(src.as_ref(), b"\x1b[?2026h") else {
                return Ok(None);
            };

            let _ = src.split_to(begin_code);
            self.begin_code_found = true;
        };

        let Some(end_code) = memchr::memmem::rfind(src.as_ref(), b"\x1b[?2026l") else {
            return Ok(None);
        };

        self.begin_code_found = false;

        Ok(Some(src.split_to(end_code + 1)))
    }
}

pub struct MpvClient {
    // mpv: Child,
    observe_property_id: AtomicU64,
    outgoing_requests_sender: Sender<(MpvCommand, oneshot::Sender<MpvEvent>)>,
    time_pos: Arc<AtomicU64>,
    time_remaining: Arc<AtomicU64>,
    paused: Arc<AtomicBool>,
    path: Arc<ArcSwap<String>>,
    pub notify: Arc<Notify>,
}

impl MpvClient {
    pub async fn new() -> Result<Self, LinesCodecError> {
        let _ = std::fs::remove_file("/tmp/bplayer-socket");

        let mpv = Command::new("mpv")
            .stderr(Stdio::null())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .args([
                "--vo=chafa",
                "--vo-chafa-rows=0",
                "--vo-chafa-cols=0",
                "--vo-chafa-top=0",
                "--vo-chafa-left=0",
                "--vo-chafa-config-clear=no",
                "--vo-chafa-alt-screen=no",
                "--video-latency-hacks=yes",
                "--video-sync=desync",
                "--video-osd=no",
                "--osc=no",
                "--profile=sw-fast",
                "--terminal=no",
                "--input-ipc-server=/tmp/bplayer-socket",
                "--idle",
            ])
            .kill_on_drop(true)
            .spawn()?;

        #[cfg(unix)]
        let ipc = loop {
            let stream = UnixSocket::new_stream()?
                .connect("/tmp/bplayer-socket")
                .await;

            match stream {
                Ok(s) => break s,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }

            time::sleep(Duration::from_millis(50)).await;
        };

        #[cfg(windows)]
        let ipc = loop {
            match ClientOptions::new().open(r"\\.\pipe\tmp/bplayer-socket") {
                Ok(client) => break client,
                Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }

            time::sleep(Duration::from_millis(50)).await;
        };

        let time_remaining = Arc::new(AtomicU64::new(0));
        let time_pos = Arc::new(AtomicU64::new(0));
        let paused = Arc::new(AtomicBool::new(true));
        let path = Arc::new(ArcSwap::from_pointee(String::new()));
        let notify = Arc::new(Notify::new());
        let (requests_tx, mut requests_rx) = tokio::sync::mpsc::channel(8);

        let mpv_client = MpvClient {
            // mpv,
            observe_property_id: AtomicU64::new(1),
            outgoing_requests_sender: requests_tx,
            time_pos: Arc::clone(&time_pos),
            time_remaining: Arc::clone(&time_remaining),
            paused: Arc::clone(&paused),
            path: Arc::clone(&path),
            notify: Arc::clone(&notify),
        };

        tokio::spawn(async move {
            // Explicitly make sure we
            // don't drop this
            let mpv = mpv;

            let mut stdout = FramedRead::new(
                mpv.stdout.ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::NotFound,
                        "Stdout wasn't present on MPV process",
                    )
                })?,
                MpvStdoutCodec::default(),
            );

            let mut prev_frame = BytesMut::new();

            while let Some(frame) = stdout.next().await {
                let frame = frame?;
                if prev_frame != frame {
                    let mut io_stdout = io::stdout().lock();
                    io_stdout
                        .queue(cursor::SavePosition)?
                        .queue(style::Print(unsafe {
                            std::str::from_utf8_unchecked(&frame)
                        }))?
                        .queue(cursor::RestorePosition)?;
                }
                prev_frame = frame;
            }

            // time::sleep(Duration::from_hours(24)).await;

            Ok::<_, io::Error>(())
        });

        tokio::spawn(async move {
            let mut ipc = Framed::new(ipc, MpvIpcCodec(LinesCodec::new()));
            let mut requests: Slab<oneshot::Sender<MpvEvent>> = Slab::new();

            loop {
                tokio::select! {
                    frame = ipc.next() => {
                        let Some(frame) = frame else {
                            break;
                        };
                        let frame = frame?;
                        let response = frame.get();

                        match response {
                            MpvResponse::Response {
                                request_id, ..
                            } => {
                                let Some(request_id) = request_id else {
                                    panic!("no request_id")
                                    // continue;
                                };
                                let Some(sender) = requests.try_remove(*request_id) else {
                                    panic!("no_sender");
                                    // continue;
                                };

                                // if error != "success" {
                                //     panic!("{}", error);
                                // }

                                let _ = sender.send(frame);
                            }
                            MpvResponse::Shutdown => return Ok(()),
                            MpvResponse::PropertyChange { name, data } => {
                                match name.as_ref() {
                                    "time-pos" => {
                                        if let Some(data) = data.as_f64() {
                                            if data > 0.0 {
                                                time_pos.store(
                                                    Duration::from_secs_f64(data).as_secs(),
                                                    std::sync::atomic::Ordering::Release,
                                                );
                                            }
                                        }
                                    }
                                    "time-remaining" => {
                                        if let Some(data) = data.as_f64() {
                                            if data > 0.0 {
                                                time_remaining.store(
                                                    Duration::from_secs_f64(data).as_secs(),
                                                    std::sync::atomic::Ordering::Release,
                                                );
                                            }
                                        }
                                    }
                                    "pause" => {
                                        if let Some(data) = data.as_bool() {
                                            paused.store(data, std::sync::atomic::Ordering::Release);
                                        }
                                    }
                                    "path" => {
                                        if let Some(data) = data.as_str() {
                                            path.store(Arc::new(data.to_owned()));
                                        }
                                    }
                                    _ => {}
                                }
                                notify.notify_one();
                            }
                            _ => {}
                        }
                    }
                    request = requests_rx.recv() => if let Some((mut request, tx)) = request {
                        let next_slot = requests.vacant_entry();
                        request.request_id = next_slot.key();
                        ipc.send(request).await.unwrap();
                        next_slot.insert(tx);
                    }
                }
            }

            Ok::<_, LinesCodecError>(())
        });

        future::try_join4(
            mpv_client.observe_property("time-pos"),
            mpv_client.observe_property("time-remaining"),
            mpv_client.observe_property("pause"),
            mpv_client.observe_property("path"),
        )
        .await?;

        Ok(mpv_client)
    }

    pub async fn command(
        &self,
        command: Vec<serde_json::Value>,
    ) -> Option<Result<MpvEvent, LinesCodecError>> {
        let (tx, rx) = oneshot::channel();
        self.outgoing_requests_sender
            .send((
                MpvCommand {
                    command,
                    request_id: 0,
                },
                tx,
            ))
            .await
            .unwrap();

        rx.await.map(Ok).ok()
    }

    pub async fn observe_property(&self, property: impl Display) -> Result<(), LinesCodecError> {
        if let Some(Err(e)) = self
            .command(vec![
                json!("observe_property"),
                json!(self
                    .observe_property_id
                    .fetch_add(1, std::sync::atomic::Ordering::AcqRel)),
                json!(property.to_string()),
            ])
            .await
        {
            return Err(e);
        }

        Ok(())
    }

    pub async fn change_size(
        &self,
        top_left: Position,
        size: WindowSize,
    ) -> Result<(), LinesCodecError> {
        future::join(
            future::join3(
                self.command(vec![
                    json!("set_property"),
                    json!("vo-chafa-cols"),
                    json!(size.columns),
                ]),
                self.command(vec![
                    json!("set_property"),
                    json!("vo-chafa-rows"),
                    json!(size.rows),
                ]),
                self.command(vec![
                    json!("set_property"),
                    json!("vo-chafa-top"),
                    json!(top_left.y + 1),
                ]),
            ),
            future::join3(
                self.command(vec![
                    json!("set_property"),
                    json!("vo-chafa-left"),
                    json!(top_left.x + 1),
                ]),
                self.command(vec![
                    json!("set_property"),
                    json!("vo-chafa-width"),
                    json!(size.width),
                ]),
                self.command(vec![
                    json!("set_property"),
                    json!("vo-chafa-height"),
                    json!(size.height),
                ]),
            ),
        )
        .await;

        Ok(())
    }

    pub fn time_pos(&self) -> u64 {
        self.time_pos.load(std::sync::atomic::Ordering::Acquire)
    }

    pub fn time_remaining(&self) -> u64 {
        self.time_remaining
            .load(std::sync::atomic::Ordering::Acquire)
    }

    pub fn paused(&self) -> bool {
        self.paused.load(std::sync::atomic::Ordering::Acquire)
    }

    pub fn path(&self) -> Arc<String> {
        self.path.load_full()
    }
}
