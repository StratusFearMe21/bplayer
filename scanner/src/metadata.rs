use std::{
    borrow::Cow,
    fmt::Display,
    io,
    num::{NonZeroU32, NonZeroUsize},
    ops::Deref,
    path::Path,
    time::{Duration, SystemTime},
};

use jiff::civil;
use serde::{Deserialize, Serialize};
use symphonia::core::{
    formats::{FormatOptions, TrackType, probe::Hint},
    io::MediaSourceStream,
    meta::{MetadataOptions, RawValue, StandardTag},
    units::{self, Timestamp},
};
use uuid::Uuid;
use yoke::{Yoke, Yokeable};

use crate::{DbKey, DbKeyYoke, StableBytes};

mod serde_jiff_date {
    use jiff::civil;
    use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error};

    #[derive(Serialize, Deserialize)]
    pub struct Date(i16, i8, i8);

    pub fn serialize<S>(date: &civil::Date, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        Date(date.year(), date.month(), date.day()).serialize(serializer)
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<civil::Date, D::Error>
    where
        D: Deserializer<'de>,
    {
        let date = Date::deserialize(deserializer)?;

        civil::Date::new(date.0, date.1, date.2).map_err(|e| D::Error::custom(e))
    }
}

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq)]
pub struct AggregateMetadata {
    pub num_tracks: usize,
    pub len: Option<Duration>,
}

impl TryFrom<&[u8]> for AggregateMetadata {
    type Error = io::Error;

    fn try_from(value: &[u8]) -> Result<Self, Self::Error> {
        postcard::from_bytes(value).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }
}

#[derive(Debug, Deserialize, Serialize, Yokeable, Clone)]
pub struct AlbumMetadata<'a> {
    pub album_artist_name: Cow<'a, str>,
    pub release_name: Cow<'a, str>,
    pub album_artist_mbids: Vec<Uuid>,
    pub aggregate_metadata: AggregateMetadata,
    #[serde(with = "serde_jiff_date")]
    pub date: civil::Date,
}

#[derive(Debug, Deserialize, Serialize, Yokeable, Clone)]
pub struct TrackMetadata<'a> {
    pub artist_name: Cow<'a, str>,
    pub artists: Vec<Cow<'a, str>>,
    pub artist_mbids: Vec<Uuid>,
    pub track_name: Cow<'a, str>,
    pub track_number: (u64, u64),
    pub album_metadata: AlbumMetadata<'a>,
    pub recording_mbid: Uuid,
    pub last_modified: SystemTime,
    pub size: u64,
    pub sample_rate: Option<NonZeroU32>,
    pub channel_count: Option<NonZeroUsize>,
    pub bits_per_sample: Option<NonZeroU32>,
    pub duration: Option<Duration>,
    pub path: Cow<'a, Path>,
}

impl TrackMetadata<'_> {
    pub fn new(path: &Path) -> Result<Self, symphonia::core::errors::Error> {
        let path = std::fs::canonicalize(path)?;
        let src = std::fs::File::open(&path)?;
        let (size, last_modified) = {
            let metadata = src.metadata()?;
            (
                metadata.len(),
                metadata.modified().unwrap_or_else(|_| SystemTime::now()),
            )
        };

        // Create a probe hint using the file's extension. [Optional]
        let mut hint = Hint::new();
        if let Some(extension) = path.extension() {
            hint.with_extension(extension.to_string_lossy().as_ref());
        }

        // Use the default options for metadata and format readers.
        let meta_opts: MetadataOptions = Default::default();
        let fmt_opts: FormatOptions = Default::default();

        // Probe the media source.
        let mut probed = symphonia::default::get_probe().probe(
            &hint,
            MediaSourceStream::new(Box::new(src), Default::default()),
            fmt_opts,
            meta_opts,
        )?;

        let mut track_metadata = {
            let default_track = probed.default_track(TrackType::Audio);
            let duration = default_track
                .and_then(|t| {
                    t.duration
                        .and_then(|n| n.timestamp_from(Timestamp::ZERO))
                        .or_else(|| {
                            t.num_frames.and_then(|nf| {
                                Timestamp::ZERO.checked_add(units::Duration::new(nf))
                            })
                        })
                        .and_then(|n| t.time_base.and_then(|tb| tb.calc_time(n)))
                })
                .map(|time| Duration::from_secs_f64(time.as_secs_f64()));
            TrackMetadata {
                artist_name: Cow::Borrowed("Unknown"),
                artists: Vec::new(),
                album_metadata: AlbumMetadata {
                    album_artist_name: Cow::Borrowed("Unknown"),
                    release_name: Cow::Borrowed("Unknown"),
                    album_artist_mbids: Vec::new(),
                    aggregate_metadata: AggregateMetadata {
                        num_tracks: 1,
                        len: duration,
                    },
                    date: civil::Date::ZERO,
                },
                track_name: Cow::Owned(
                    path.file_name()
                        .and_then(|f| f.to_str())
                        .unwrap_or("Unknown")
                        .to_owned(),
                ),
                track_number: (0, 0),
                artist_mbids: Vec::new(),
                recording_mbid: Uuid::new_v5(
                    &Uuid::new_v8(*b"recording-namesp"),
                    path.as_os_str().as_encoded_bytes(),
                ),
                last_modified,
                size,
                sample_rate: default_track
                    .and_then(|t| t.codec_params.as_ref())
                    .and_then(|p| p.audio())
                    .and_then(|p| p.sample_rate)
                    .and_then(NonZeroU32::new),
                channel_count: default_track
                    .and_then(|t| t.codec_params.as_ref())
                    .and_then(|p| p.audio())
                    .and_then(|p| p.channels.as_ref())
                    .map(|c| c.count())
                    .and_then(NonZeroUsize::new),
                bits_per_sample: default_track
                    .and_then(|t| t.codec_params.as_ref())
                    .and_then(|p| p.audio())
                    .and_then(|p| p.bits_per_sample)
                    .and_then(NonZeroU32::new),
                duration,
                path: Cow::Owned(path),
            }
        };

        let mut original_release_date = None;
        let mut original_release_year = None;
        let mut date = None;

        for tag in probed
            .metadata()
            .current()
            .map(|c| c.media.tags.iter())
            .into_iter()
            .flatten()
        {
            match &tag.std {
                Some(StandardTag::Artist(t)) if tag.raw.key == "com.apple.iTunes:ARTISTS" => {
                    track_metadata.artists.push(Cow::Owned(t.deref().clone()));
                }
                Some(StandardTag::Artist(tag)) => {
                    track_metadata.artist_name = Cow::Owned(tag.deref().clone())
                }
                Some(StandardTag::AlbumArtist(tag)) => {
                    track_metadata.album_metadata.album_artist_name =
                        Cow::Owned(tag.deref().clone())
                }
                Some(StandardTag::TrackTitle(tag)) => {
                    track_metadata.track_name = Cow::Owned(tag.deref().clone())
                }
                Some(StandardTag::Album(tag)) => {
                    track_metadata.album_metadata.release_name = Cow::Owned(tag.deref().clone())
                }
                Some(StandardTag::DiscNumber(tag)) => track_metadata.track_number.0 = *tag,
                Some(StandardTag::TrackNumber(tag)) => track_metadata.track_number.1 = *tag,
                Some(StandardTag::MusicBrainzReleaseTrackId(tag)) => {
                    track_metadata.recording_mbid = Uuid::parse_str(&tag).unwrap();
                }
                Some(StandardTag::OriginalReleaseYear(year)) => {
                    original_release_year = civil::Date::new(*year as _, 1, 1).ok()
                }
                Some(StandardTag::ReleaseDate(tag)) => {
                    date = tag.parse::<civil::Date>().ok();
                }
                Some(StandardTag::OriginalReleaseDate(tag)) => {
                    original_release_date = tag.parse::<civil::Date>().ok()
                }
                Some(StandardTag::MusicBrainzArtistId(tag)) => {
                    track_metadata
                        .artist_mbids
                        .push(Uuid::parse_str(&tag).unwrap());
                }
                Some(StandardTag::MusicBrainzAlbumArtistId(tag)) => {
                    track_metadata
                        .album_metadata
                        .album_artist_mbids
                        .push(Uuid::parse_str(&tag).unwrap());
                }
                _ => match tag.raw.key.as_str() {
                    "TXXX:Artists"
                    | "TXXX:ARTISTS"
                    | "com.apple.iTunes:ARTISTS"
                    | "WM/ARTISTS"
                    | "Artists"
                    | "ARTISTS" => {
                        let RawValue::String(tag) = &tag.raw.value else {
                            unreachable!()
                        };
                        track_metadata.artists.push(Cow::Owned(tag.deref().clone()));
                    }
                    _ => {}
                },
            }
        }

        track_metadata.album_metadata.date = date
            .or(original_release_date)
            .or(original_release_year)
            .unwrap_or(civil::Date::ZERO);

        if track_metadata.artists.is_empty() {
            track_metadata
                .artists
                .push(track_metadata.artist_name.clone());
        }

        Ok(track_metadata)
    }
}

impl Display for AlbumMetadata<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(f, "Album: {}", self.release_name)?;
        writeln!(f, "Album Artist: {}", self.album_artist_name)?;
        writeln!(f, "Date: {}", self.date)
    }
}

impl Display for TrackMetadata<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(f, "{}. {}", self.track_number.1, self.track_name)?;
        writeln!(f)?;
        writeln!(f, "Artist: {}", self.artist_name)?;
        writeln!(f, "{}", self.album_metadata)?;
        writeln!(f)?;
        write!(
            f,
            "{}:{:02}",
            self.duration
                .map(|duration| duration.as_secs() / 60)
                .unwrap_or(0),
            self.duration
                .map(|duration| duration.as_secs() % 60)
                .unwrap_or(0),
        )?;
        if let Some(extension) = self.path.extension().and_then(|e| e.to_str()) {
            write!(f, " | {}", extension)?;
        }
        if let Some(sample_rate) = self.sample_rate.map(|n| n.get())
            && sample_rate > 44100
        {
            write!(f, " | {} kHz", sample_rate)?;
        }
        if let Some(bits_per_sample) = self.bits_per_sample.map(|n| n.get())
            && bits_per_sample > 16
        {
            write!(f, " | {} bit", bits_per_sample)?;
        }
        Ok(())
    }
}

impl Display for AggregateMetadata {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.num_tracks)?;
        if let Some(len) = self.len {
            if len > Duration::from_mins(60) {
                write!(
                    f,
                    " | {}:{:02}:{:02}",
                    len.as_secs() / 3600,
                    (len.as_secs() % 3600) / 60,
                    len.as_secs() % 60,
                )?;
            } else {
                write!(f, " | {}:{:02}", len.as_secs() / 60, len.as_secs() % 60,)?;
            }
        }
        Ok(())
    }
}

impl PartialEq for TrackMetadata<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

impl Eq for TrackMetadata<'_> {}

impl PartialOrd for TrackMetadata<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for TrackMetadata<'_> {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (&self.album_metadata, self.track_number).cmp(&(&other.album_metadata, other.track_number))
    }
}

impl AsRef<str> for TrackMetadata<'_> {
    fn as_ref(&self) -> &str {
        self.track_name.as_ref()
    }
}

impl PartialEq for AlbumMetadata<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

impl Eq for AlbumMetadata<'_> {}

impl PartialOrd for AlbumMetadata<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for AlbumMetadata<'_> {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.release_name.as_ref().cmp(other.release_name.as_ref())
    }
}

impl AsRef<str> for AlbumMetadata<'_> {
    fn as_ref(&self) -> &str {
        self.release_name.as_ref()
    }
}

impl AsRef<AggregateMetadata> for AlbumMetadata<'_> {
    fn as_ref(&self) -> &AggregateMetadata {
        &self.aggregate_metadata
    }
}

impl AsMut<AggregateMetadata> for AlbumMetadata<'_> {
    fn as_mut(&mut self) -> &mut AggregateMetadata {
        &mut self.aggregate_metadata
    }
}

impl AsRef<AggregateMetadata> for AggregateMetadata {
    fn as_ref(&self) -> &AggregateMetadata {
        self
    }
}

impl AsMut<AggregateMetadata> for AggregateMetadata {
    fn as_mut(&mut self) -> &mut AggregateMetadata {
        self
    }
}

impl TrackMetadata<'_> {
    pub fn artist_mbids(&self) -> impl Iterator<Item = (&Cow<'_, str>, &Uuid)> {
        self.artists.iter().zip(self.artist_mbids.iter())
    }
}

#[repr(transparent)]
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct TrackYoke(Yoke<TrackMetadata<'static>, StableBytes>);

impl TrackYoke {
    pub fn new(value: bytes::Bytes) -> Result<Self, io::Error> {
        Ok(Self(
            Yoke::try_attach_to_cart(StableBytes(value), |e| postcard::from_bytes(e))
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?,
        ))
    }

    pub fn get<'a>(&'a self) -> &'a TrackMetadata<'a> {
        self.0.get()
    }
}

impl AsRef<str> for TrackYoke {
    fn as_ref(&self) -> &str {
        self.get().as_ref()
    }
}

#[repr(transparent)]
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct AlbumYoke(Yoke<AlbumMetadata<'static>, StableBytes>);

impl AlbumYoke {
    pub fn new(value: bytes::Bytes) -> Result<Self, io::Error> {
        Ok(Self(
            Yoke::try_attach_to_cart(StableBytes(value.into()), |e| postcard::from_bytes(e))
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?,
        ))
    }

    pub fn get<'a>(&'a self) -> &'a AlbumMetadata<'a> {
        self.0.get()
    }
}

impl AsRef<str> for AlbumYoke {
    fn as_ref(&self) -> &str {
        self.get().as_ref()
    }
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct AlbumWithMetadata(DbKeyYoke, AlbumYoke);

impl AlbumWithMetadata {
    pub fn new(db_key_yoke: DbKeyYoke, album_yoke: AlbumYoke) -> Self {
        Self(db_key_yoke, album_yoke)
    }

    pub fn db_prefix<'a>(&'a self) -> &'a DbKey<'a> {
        self.0.get()
    }

    pub fn album_metadata<'a>(&'a self) -> &'a AlbumMetadata<'a> {
        self.1.get()
    }
}

impl AsRef<str> for AlbumWithMetadata {
    fn as_ref(&self) -> &str {
        self.album_metadata().as_ref()
    }
}
#[derive(Clone, PartialEq, Eq)]
pub struct DbKeyWithAggregate(DbKeyYoke, AggregateMetadata);

impl DbKeyWithAggregate {
    pub fn new(db_key_yoke: DbKeyYoke, aggregate_metadata: AggregateMetadata) -> Self {
        Self(db_key_yoke, aggregate_metadata)
    }

    pub fn db_prefix<'a>(&'a self) -> &'a DbKey<'a> {
        self.0.get()
    }

    pub fn aggregate_metadata(&self) -> &AggregateMetadata {
        &self.1
    }
}

impl PartialOrd for DbKeyWithAggregate {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for DbKeyWithAggregate {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.0.cmp(&other.0)
    }
}

impl AsRef<str> for DbKeyWithAggregate {
    fn as_ref(&self) -> &str {
        self.db_prefix().as_ref()
    }
}
