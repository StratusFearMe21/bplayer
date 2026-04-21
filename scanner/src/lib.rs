#[cfg(target_os = "linux")]
use std::process::Stdio;
use std::{borrow::Cow, ffi::OsStr, io, ops::Deref, path::Path, time::SystemTime};

use fjall::{
    CompressionType, Database, Keyspace, KeyspaceCreateOptions, Readable, UserValue,
    config::CompressionPolicy,
};
use indicatif::{
    MultiProgress, ParallelProgressIterator, ProgressBar, ProgressIterator, ProgressStyle,
};
use itertools::Itertools;
use musicbrainz_rs::{Fetch, entity};
use rayon::iter::{IntoParallelIterator, ParallelBridge, ParallelIterator};
use serde::{Serialize, de::DeserializeOwned};
use stable_deref_trait::StableDeref;
use uuid::Uuid;
use walkdir::{DirEntry, WalkDir};
use yoke::CloneableCart;

use crate::{
    db_key::{DbKey, DbKeyYoke},
    metadata::{
        AggregateMetadata, AlbumWithMetadata, AlbumYoke, DbKeyWithAggregate, TrackMetadata,
        TrackYoke,
    },
};

pub mod db_key;
pub mod metadata;

pub type Slice = fjall::Slice;

struct WalkDirSkipper {
    music_dir_keyspace: Keyspace,
    walkdir: walkdir::IntoIter,
    progress_bar: ProgressBar,
}

macro_rules! music_dir {
    () => {
        "md\0"
    };
    ($entry:expr) => {{
        format!(
            concat!(music_dir!(), "{}"),
            std::fs::canonicalize($entry)?.display()
        )
    }};
}

#[repr(transparent)]
#[derive(Clone)]
pub struct StableBytes(bytes::Bytes);

impl Deref for StableBytes {
    type Target = [u8];

    fn deref(&self) -> &Self::Target {
        self.0.deref()
    }
}

unsafe impl StableDeref for StableBytes {}
unsafe impl CloneableCart for StableBytes {}

// pub use {album_entry, file_entry};

impl Iterator for WalkDirSkipper {
    type Item = Result<DirEntry, fjall::Error>;

    fn next(&mut self) -> Option<Self::Item> {
        if let Some(e) = self.walkdir.next() {
            if let Some(e) = e
                .map_err(|e| {
                    let e: io::Error = e.into();
                    e.into()
                })
                .and_then(|entry| {
                    if entry.file_type().is_dir() {
                        let last_modified = entry
                            .metadata()
                            .map_err(|e| {
                                let e: io::Error = e.into();
                                let e: fjall::Error = e.into();
                                e
                            })?
                            .modified()?;
                        let last_modified_serialized = postcard::to_allocvec(&last_modified)
                            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                        let key = music_dir!(entry.path());
                        let modification_time = self.music_dir_keyspace.get(&key)?;
                        self.music_dir_keyspace
                            .insert(key, last_modified_serialized.as_slice())?;
                        if let Some(modification_time) = modification_time {
                            let last_scanned: SystemTime = postcard::from_bytes(&modification_time)
                                .map_err(|e| io::Error::new(std::io::ErrorKind::InvalidData, e))?;

                            if last_modified <= last_scanned {
                                self.walkdir.skip_current_dir();
                            }
                        }
                        self.next().map_or_else(
                            || Ok(None),
                            |e| {
                                e.map_or_else(Err, |o| {
                                    self.progress_bar
                                        .set_message(entry.path().display().to_string());
                                    Ok(Some(o))
                                })
                            },
                        )
                    } else {
                        Ok::<Option<DirEntry>, fjall::Error>(Some(entry))
                    }
                })
                .map_or_else(|e| Some(Err(e)), |o| o.map(Ok))
            {
                Some(e)
            } else {
                self.next()
            }
        } else {
            None
        }
    }
}

#[derive(Clone)]
pub struct SongsDb {
    db: Database,
    default: Keyspace,
    music_dir: Keyspace,
    file_entry: Keyspace,
    album_entry: Keyspace,
    artist_entry: Keyspace,
    album_artist_mbid: Keyspace,
    album_artist_entry: Keyspace,
    year_entry: Keyspace,
}

fn keyspace_create_options() -> KeyspaceCreateOptions {
    KeyspaceCreateOptions::default()
        .expect_point_read_hits(true)
        .data_block_compression_policy(CompressionPolicy::all(CompressionType::Lz4))
}

impl SongsDb {
    pub fn open() -> Result<Self, fjall::Error> {
        let db = fjall::Database::builder(
            dirs::cache_dir()
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "Cannot find cache dir"))?
                .join("bplayer"),
        )
        .open()?;
        let default_keyspace = db.keyspace("default", keyspace_create_options)?;
        let music_dir_keyspace = db.keyspace(music_dir!(), keyspace_create_options)?;
        let file_entry_keyspace = db.keyspace("file_entry", keyspace_create_options)?;
        let album_entry_keyspace = db.keyspace("album_entry", keyspace_create_options)?;
        let artist_entry_keyspace = db.keyspace("artist_entry", keyspace_create_options)?;
        let album_artist_mbid_keyspace =
            db.keyspace("album_artist_mbid", keyspace_create_options)?;
        let album_artist_entry_keyspace =
            db.keyspace("album_artist_entry", keyspace_create_options)?;
        let year_entry_keyspace = db.keyspace("year_entry", keyspace_create_options)?;
        for dir in default_keyspace.prefix(music_dir!()) {
            let dir = dir.key()?;
            let dir = unsafe {
                Path::new(OsStr::from_encoded_bytes_unchecked(
                    &dir[music_dir!().len()..],
                ))
            };
            if !dir.exists() {
                let uuid = default_keyspace.get(DbKey::music_dir_uuid_entry(dir)?.to_bytes()?)?;
                if let Some(uuid) = unsafe {
                    uuid.as_ref()
                        .map(|uuid| std::str::from_utf8_unchecked(uuid))
                } && cfg!(target_os = "linux")
                {
                    if !std::process::Command::new("udisksctl")
                        .args(["mount", "-b", &format!("/dev/disk/by-uuid/{}", uuid)])
                        .status()
                        .unwrap()
                        .success()
                    {
                        return Err(io::Error::new(
                            io::ErrorKind::PermissionDenied,
                            "Music dir couldn't be mounted",
                        )
                        .into());
                    }
                } else {
                    return Err(io::Error::new(
                        io::ErrorKind::NotFound,
                        "Music dir doesn't exist or isn't monuted",
                    )
                    .into());
                }
            }
        }
        let db = Self {
            db,
            default: default_keyspace,
            music_dir: music_dir_keyspace,
            file_entry: file_entry_keyspace,
            album_entry: album_entry_keyspace,
            artist_entry: artist_entry_keyspace,
            album_artist_mbid: album_artist_mbid_keyspace,
            album_artist_entry: album_artist_entry_keyspace,
            year_entry: year_entry_keyspace,
        };
        Ok(db)
    }

    pub fn scan(&self, directory: impl AsRef<Path>) -> Result<(), fjall::Error> {
        let artist_namespace = Uuid::new_v8(*b"artist_namespace");
        let album_artist_namespace = Uuid::new_v8(*b"album_artist_nsp");

        let multi_progress = MultiProgress::new();

        let progress_bar_style = ProgressStyle::with_template(
            "{spinner:.green} [{elapsed_precise}] [{wide_bar:.cyan/blue}] {pos}/{len} ({msg})",
        )
        .unwrap()
        .progress_chars("#>-");

        let spinner_style =
            ProgressStyle::with_template("{spinner:.green} [{elapsed_precise}] {pos} ({msg})")
                .unwrap();

        let pass_bar =
            multi_progress.add(ProgressBar::new(4).with_style(progress_bar_style.clone()));

        pass_bar.set_message("Parsing audio file tags");
        let track_metadata = {
            let progress_bar = multi_progress.insert_after(
                &pass_bar,
                ProgressBar::new_spinner().with_style(spinner_style.clone()),
            );

            WalkDirSkipper {
                music_dir_keyspace: self.music_dir.clone(),
                walkdir: WalkDir::new(directory.as_ref()).into_iter(),
                progress_bar: progress_bar.clone(),
            }
            .par_bridge()
            .progress_with(progress_bar)
            .filter_map(|i| {
                let i = i.map(|i| i.into_path()).ok()?;
                TrackMetadata::new(&i).ok()
            })
            .collect::<Vec<_>>()
        };

        pass_bar.inc(1);

        pass_bar.set_message("Inserting tags into DB");
        for track_metadata in track_metadata
            .iter()
            .progress_with(multi_progress.insert_after(
                &pass_bar,
                ProgressBar::new(track_metadata.len() as _).with_style(progress_bar_style.clone()),
            ))
        {
            if !track_metadata.artist_mbids.is_empty()
                && !track_metadata.album_metadata.album_artist_mbids.is_empty()
            {
                self.insert_file(&track_metadata, false)?;
            }
        }

        pass_bar.inc(1);

        {
            pass_bar.set_message("Filling in unresolved Album artist MBIDS");
            let progress_bar = multi_progress.insert_after(
                &pass_bar,
                ProgressBar::new_spinner().with_style(spinner_style.clone()),
            );

            self.db
                .snapshot()
                .iter(&self.album_artist_entry)
                .map(|e| {
                    let (key, value) = e.into_inner()?;
                    Ok::<_, fjall::Error>((DbKey::from_bytes_owned(key.into())?, value))
                })
                .dedup_by(|a, b| {
                    if let (
                        Ok(DbKey::AritstAlbumEntry { mbid: mbid_a, .. }),
                        Ok(DbKey::AritstAlbumEntry { mbid: mbid_b, .. }),
                    ) = (
                        a.as_ref().map(|(a, _)| a.get()),
                        b.as_ref().map(|(b, _)| b.get()),
                    ) {
                        mbid_a == mbid_b
                    } else {
                        false
                    }
                })
                .par_bridge()
                .try_for_each(|artist| {
                    let (artist, file_path) = artist?;
                    let DbKey::AritstAlbumEntry { mbid, .. } = artist.get() else {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "The database bugged out",
                        )
                        .into());
                    };

                    if !self.album_artist_mbid.contains_key(mbid.as_bytes())? {
                        let Some(file_entry) = self.get_file_entry(file_path)? else {
                            return Ok(());
                        };

                        let album_artist_name = &file_entry.get().album_metadata.album_artist_name;
                        progress_bar.set_message(format!(
                            "Filling in artist name for: {}",
                            album_artist_name
                        ));

                        if let Ok(artist) = entity::artist::Artist::fetch()
                            .id(mbid.hyphenated().encode_lower(&mut Uuid::encode_buffer()))
                            .execute()
                            && !artist.name.is_empty()
                        {
                            self.insert_default_entry(
                                DbKey::album_artist_entry(Cow::Borrowed(&artist.name), *mbid)
                                    .to_bytes()?,
                                &file_entry.get().album_metadata.aggregate_metadata,
                            )?;
                        } else {
                            multi_progress.println(format!(
                                "Failed to get album artist name for: {}",
                                album_artist_name
                            ))?;
                            self.insert_default_entry(
                                DbKey::album_artist_entry(Cow::Borrowed(album_artist_name), *mbid)
                                    .to_bytes()?,
                                &file_entry.get().album_metadata.aggregate_metadata,
                            )?;
                        }
                        self.album_artist_mbid.insert(mbid.as_bytes(), [])?;
                        progress_bar.inc(1);
                    }

                    Ok::<_, fjall::Error>(())
                })?;
        }

        pass_bar.inc(1);

        pass_bar.set_message("Inserting tracks with no MBIDs");
        let track_metadata_len = track_metadata.len() as _;
        track_metadata
            .into_par_iter()
            .progress_with(multi_progress.insert_after(
                &pass_bar,
                ProgressBar::new(track_metadata_len).with_style(progress_bar_style.clone()),
            ))
            .map(Ok::<_, fjall::Error>)
            .try_for_each(|i| {
                let mut track_metadata = i?;

                let artist_mbids_empty = track_metadata.artist_mbids.is_empty();
                let album_artist_mbids_empty =
                    track_metadata.album_metadata.album_artist_mbids.is_empty();

                if artist_mbids_empty {
                    for artist in track_metadata.artists.iter() {
                        if let Some(entry) = self.get_artist_entries(artist)?.next() {
                            if let DbKey::ArtistEntry { mbid, .. } = entry?.db_prefix() {
                                track_metadata.artist_mbids.push(*mbid);
                            }
                        } else {
                            let mbid = uuid::Uuid::new_v5(&artist_namespace, artist.as_bytes());
                            track_metadata.artist_mbids.push(mbid);
                        }
                    }
                }

                if album_artist_mbids_empty {
                    if let Some(entry) = self
                        .get_album_artist_entries(&track_metadata.album_metadata.album_artist_name)?
                        .next()
                    {
                        if let DbKey::AlbumArtistEntry { mbid, .. } = entry?.db_prefix() {
                            track_metadata.album_metadata.album_artist_mbids.push(*mbid);
                        }
                    } else if let Some(entry) = self
                        .get_artist_entries(&track_metadata.album_metadata.album_artist_name)?
                        .next()
                    {
                        if let DbKey::ArtistEntry { mbid, .. } = entry?.db_prefix() {
                            track_metadata.album_metadata.album_artist_mbids.push(*mbid);
                        }
                    } else {
                        let mbid = uuid::Uuid::new_v5(
                            &album_artist_namespace,
                            track_metadata.album_metadata.album_artist_name.as_bytes(),
                        );
                        track_metadata.album_metadata.album_artist_mbids.push(mbid);
                    }
                }

                if artist_mbids_empty || album_artist_mbids_empty {
                    self.insert_file(&track_metadata, true)?;
                }
                Ok::<_, fjall::Error>(())
            })?;
        #[cfg(target_os = "linux")]
        {
            self.default.insert(music_dir!(&directory), [])?;
            let mount_disk = std::process::Command::new("sh")
                .args([
                    "-c",
                    &format!("findmnt -nvoSOURCE -T {}", directory.as_ref().display()),
                ])
                .stdin(Stdio::inherit())
                .stderr(Stdio::inherit())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();

            let fs_mount =
                String::from_utf8(mount_disk.wait_with_output().unwrap().stdout).unwrap();
            let fs_mount = Path::new(fs_mount.trim());
            let disks_by_uuid = Path::new("/dev/disk/by-uuid");
            for disk in std::fs::read_dir(disks_by_uuid)? {
                let disk = disk?;
                if disk.path().is_symlink()
                    && std::fs::canonicalize(disks_by_uuid.join(disk.path().read_link()?))?
                        == fs_mount
                {
                    self.default.insert(
                        DbKey::music_dir_uuid_entry(directory.as_ref())?.to_bytes()?,
                        disk.path().file_name().unwrap().as_encoded_bytes(),
                    )?;
                    break;
                }
            }
        }
        pass_bar.finish_with_message("Done");
        Ok(())
    }

    pub fn insert_default_entry<
        T: AsMut<AggregateMetadata> + AsRef<AggregateMetadata> + Serialize + DeserializeOwned,
    >(
        &self,
        key: impl Into<UserValue>,
        entry: &T,
    ) -> Result<(), fjall::Error> {
        let key = key.into();
        if let Some(value) = self.default.get(&key)? {
            if let Ok(mut modified_entry) = postcard::from_bytes::<T>(&value) {
                let aggregate_metadata = entry.as_ref();
                let modified_aggregate_metadata = modified_entry.as_mut();
                modified_aggregate_metadata.num_tracks += 1;
                if let Some(duration) = aggregate_metadata.len {
                    *modified_aggregate_metadata.len.get_or_insert_default() += duration
                }
                self.default
                    .insert(key, postcard::to_allocvec(&modified_entry).unwrap())?;
            }
        } else {
            self.default
                .insert(key, postcard::to_allocvec(&entry).unwrap())?;
        }

        Ok(())
    }

    pub fn insert_file(
        &self,
        track_metadata: &TrackMetadata,
        insert_unknown_album_artists: bool,
    ) -> Result<(), fjall::Error> {
        let file_entry = DbKey::file_entry(&track_metadata.path)?.to_bytes()?;
        self.file_entry.insert(
            file_entry.clone(),
            postcard::to_allocvec(track_metadata).unwrap(),
        )?;
        self.insert_default_entry(
            DbKey::album_entry(
                Cow::Borrowed(&track_metadata.album_metadata.release_name),
                (0, 0),
            )
            .to_bytes()?,
            &track_metadata.album_metadata,
        )?;
        self.album_entry.insert(
            DbKey::album_entry(
                Cow::Borrowed(&track_metadata.album_metadata.release_name),
                track_metadata.track_number,
            )
            .to_bytes()?,
            file_entry.clone(),
        )?;
        self.insert_default_entry(
            DbKey::year_entry(track_metadata.album_metadata.date.year()).to_bytes()?,
            &track_metadata.album_metadata.aggregate_metadata,
        )?;
        self.year_entry.insert(
            DbKey::year_album_entry(
                track_metadata.album_metadata.date.year(),
                Cow::Borrowed(&track_metadata.album_metadata.release_name),
                track_metadata.track_number,
            )
            .to_bytes()?,
            file_entry.clone(),
        )?;

        for (artist, mbid) in track_metadata.artist_mbids() {
            self.insert_default_entry(
                DbKey::artist_entry(Cow::Borrowed(artist), *mbid).to_bytes()?,
                &track_metadata.album_metadata.aggregate_metadata,
            )?;
            self.artist_entry.insert(
                DbKey::artist_album_entry(
                    *mbid,
                    Cow::Borrowed(&track_metadata.album_metadata.release_name),
                    track_metadata.track_number,
                )
                .to_bytes()?,
                file_entry.clone(),
            )?;
        }

        for mbid in track_metadata.album_metadata.album_artist_mbids.iter() {
            if let Some((album_artist_name, mbid)) = track_metadata
                .artist_mbids()
                .find(|(_, artist_mbid)| *artist_mbid == mbid)
            {
                self.insert_default_entry(
                    DbKey::album_artist_entry(Cow::Borrowed(album_artist_name), *mbid)
                        .to_bytes()?,
                    &track_metadata.album_metadata.aggregate_metadata,
                )?;
                self.album_artist_mbid.insert(mbid.as_bytes(), [])?;
            } else if insert_unknown_album_artists {
                self.insert_default_entry(
                    DbKey::album_artist_entry(
                        Cow::Borrowed(&track_metadata.album_metadata.album_artist_name),
                        *mbid,
                    )
                    .to_bytes()?,
                    &track_metadata.album_metadata.aggregate_metadata,
                )?;
                self.album_artist_mbid.insert(mbid.as_bytes(), [])?;
            }
            self.album_artist_entry.insert(
                DbKey::artist_album_entry(
                    *mbid,
                    Cow::Borrowed(&track_metadata.album_metadata.release_name),
                    track_metadata.track_number,
                )
                .to_bytes()?,
                file_entry.clone(),
            )?;
        }

        Ok(())
    }

    pub fn albums(
        &self,
    ) -> Result<impl Iterator<Item = Result<AlbumWithMetadata, fjall::Error>> + use<'_>, fjall::Error>
    {
        Ok(self
            .db
            .snapshot()
            .prefix(&self.default, DbKey::album_entry_prefix().to_bytes()?)
            .map(|e| {
                let (key, value) = e.into_inner()?;
                Ok(AlbumWithMetadata::new(
                    DbKey::from_bytes_owned(key.into())?,
                    AlbumYoke::new(value.into())?,
                ))
            }))
    }

    pub fn artists(
        &self,
    ) -> Result<
        impl Iterator<Item = Result<DbKeyWithAggregate, fjall::Error>> + use<'_>,
        fjall::Error,
    > {
        Ok(self
            .db
            .snapshot()
            .prefix(&self.default, DbKey::artist_entry_prefix().to_bytes()?)
            .map(|e| {
                let (key, value) = e.into_inner()?;
                Ok(DbKeyWithAggregate::new(
                    DbKey::from_bytes_owned(key.into())?,
                    AggregateMetadata::try_from(value.as_ref())?,
                ))
            }))
    }

    pub fn album_artists(
        &self,
    ) -> Result<
        impl Iterator<Item = Result<DbKeyWithAggregate, fjall::Error>> + use<'_>,
        fjall::Error,
    > {
        Ok(self
            .db
            .snapshot()
            .prefix(
                &self.default,
                DbKey::album_artist_entry_prefix().to_bytes()?,
            )
            .map(|e| {
                let (key, value) = e.into_inner()?;
                Ok(DbKeyWithAggregate::new(
                    DbKey::from_bytes_owned(key.into())?,
                    AggregateMetadata::try_from(value.as_ref())?,
                ))
            }))
    }

    pub fn years(
        &self,
    ) -> Result<
        impl Iterator<Item = Result<DbKeyWithAggregate, fjall::Error>> + use<'_>,
        fjall::Error,
    > {
        Ok(self
            .db
            .snapshot()
            .prefix(&self.default, DbKey::year_entry_prefix().to_bytes()?)
            .map(|e| {
                let (key, value) = e.into_inner()?;
                Ok(DbKeyWithAggregate::new(
                    DbKey::from_bytes_owned(key.into())?,
                    AggregateMetadata::try_from(value.as_ref())?,
                ))
            })
            .filter(|p| {
                if let Ok(p) = p {
                    !matches!(p.db_prefix(), DbKey::YearEntry { year: 0 })
                } else {
                    true
                }
            }))
    }

    pub fn get_file_metadata(&self, path: &Path) -> Result<Option<TrackYoke>, fjall::Error> {
        self.get_file_entry(DbKey::file_entry(path)?.to_bytes()?)
    }

    pub fn get_file_entry(
        &self,
        entry: impl AsRef<[u8]>,
    ) -> Result<Option<TrackYoke>, fjall::Error> {
        if let Some(m) = self.file_entry.get(entry)? {
            Ok(Some(TrackYoke::new(m.into())?))
        } else {
            Ok(None)
        }
    }

    pub fn get_album(
        &self,
        album: &DbKey,
    ) -> Result<impl Iterator<Item = Result<TrackYoke, fjall::Error>>, fjall::Error> {
        let DbKey::AlbumEntry { name, .. } = album else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "The provided prefix is not an album",
            )
            .into());
        };
        Ok(self
            .db
            .snapshot()
            .prefix(
                &self.album_entry,
                DbKey::album_name_prefix(Cow::Borrowed(name)).to_bytes()?,
            )
            .map(move |e| {
                self.get_file_entry(e.value()?)?.ok_or_else(|| {
                    io::Error::new(io::ErrorKind::NotFound, "Could not find album").into()
                })
            }))
    }

    pub fn get_artist(
        &self,
        artist: &DbKey,
    ) -> Result<impl Iterator<Item = Result<TrackYoke, fjall::Error>>, fjall::Error> {
        let DbKey::ArtistEntry { mbid, .. } = artist else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "The provided prefix is not an artist",
            )
            .into());
        };
        self.get_artist_by_mbid(*mbid)
    }

    pub fn get_artist_by_mbid(
        &self,
        mbid: Uuid,
    ) -> Result<impl Iterator<Item = Result<TrackYoke, fjall::Error>>, fjall::Error> {
        Ok(self
            .db
            .snapshot()
            .prefix(
                &self.artist_entry,
                DbKey::artist_album_mbid_prefix(mbid).to_bytes()?,
            )
            .map(move |e| {
                self.get_file_entry(e.value()?)?.ok_or_else(|| {
                    io::Error::new(io::ErrorKind::NotFound, "Could not find artist").into()
                })
            }))
    }

    pub fn get_album_artist(
        &self,
        album_artist: &DbKey,
    ) -> Result<impl Iterator<Item = Result<TrackYoke, fjall::Error>>, fjall::Error> {
        let DbKey::AlbumArtistEntry { mbid, .. } = album_artist else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "The provided prefix is not an album artist",
            )
            .into());
        };
        self.get_album_artist_by_mbid(*mbid)
    }

    pub fn get_album_artist_by_mbid(
        &self,
        mbid: Uuid,
    ) -> Result<impl Iterator<Item = Result<TrackYoke, fjall::Error>>, fjall::Error> {
        Ok(self
            .db
            .snapshot()
            .prefix(
                &self.album_artist_entry,
                DbKey::artist_album_mbid_prefix(mbid).to_bytes()?,
            )
            .map(move |e| {
                self.get_file_entry(e.value()?)?.ok_or_else(|| {
                    io::Error::new(io::ErrorKind::NotFound, "Could not find album artist").into()
                })
            }))
    }

    pub fn get_year(
        &self,
        year: &DbKey,
    ) -> Result<impl Iterator<Item = Result<TrackYoke, fjall::Error>>, fjall::Error> {
        let DbKey::YearEntry { year } = year else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "The provided prefix is not a year entry",
            )
            .into());
        };
        self.get_year_from_i16(*year)
    }

    pub fn get_year_from_i16(
        &self,
        year: i16,
    ) -> Result<impl Iterator<Item = Result<TrackYoke, fjall::Error>>, fjall::Error> {
        Ok(self
            .db
            .snapshot()
            .prefix(&self.year_entry, DbKey::year_album_prefix(year).to_bytes()?)
            .map(move |e| {
                self.get_file_entry(e.value()?)?.ok_or_else(|| {
                    io::Error::new(io::ErrorKind::NotFound, "Could not find year").into()
                })
            }))
    }

    pub fn get_artist_entries(
        &self,
        name: &str,
    ) -> Result<
        impl Iterator<Item = Result<DbKeyWithAggregate, fjall::Error>> + use<'_>,
        fjall::Error,
    > {
        Ok(self
            .db
            .snapshot()
            .prefix(
                &self.default,
                DbKey::artist_name_prefix(Cow::Borrowed(name)).to_bytes()?,
            )
            .map(|e| {
                let (key, value) = e.into_inner()?;
                Ok(DbKeyWithAggregate::new(
                    DbKey::from_bytes_owned(key.into())?,
                    AggregateMetadata::try_from(value.as_ref())?,
                ))
            }))
    }

    pub fn get_album_artist_entries(
        &self,
        name: &str,
    ) -> Result<
        impl Iterator<Item = Result<DbKeyWithAggregate, fjall::Error>> + use<'_>,
        fjall::Error,
    > {
        Ok(self
            .db
            .snapshot()
            .prefix(
                &self.default,
                DbKey::album_artist_name_prefix(Cow::Borrowed(name)).to_bytes()?,
            )
            .map(|e| {
                let (key, value) = e.into_inner()?;
                Ok(DbKeyWithAggregate::new(
                    DbKey::from_bytes_owned(key.into())?,
                    AggregateMetadata::try_from(value.as_ref())?,
                ))
            }))
    }
}
