use std::{borrow::Cow, io, path::Path};

use bytes::{Bytes, BytesMut};
use uuid::Uuid;
use yoke::{Yoke, Yokeable};

use crate::StableBytes;

fn skip_serializing_path(path: &Path) -> bool {
    path.as_os_str().is_empty()
}

fn skip_serializing_u64(num: &u64) -> bool {
    *num == u64::MAX
}

#[derive(Debug, Yokeable, PartialEq, Eq, PartialOrd, Ord, Clone)]
pub enum DbKey<'a> {
    FileEntry {
        path: Cow<'a, Path>,
    },
    ArtistEntry {
        name: Cow<'a, str>,
        mbid: Uuid,
    },
    AlbumArtistEntry {
        name: Cow<'a, str>,
        mbid: Uuid,
    },
    AlbumEntry {
        name: Cow<'a, str>,
        disc_number: u64,
        track_number: u64,
    },
    AritstAlbumEntry {
        mbid: Uuid,
        album: Cow<'a, str>,
        disc_number: u64,
        track_number: u64,
    },
    YearAlbumEntry {
        year: i16,
        album: Cow<'a, str>,
        disc_number: u64,
        track_number: u64,
    },
    YearEntry {
        year: i16,
    },
    MusicDirUuidEntry {
        path: Cow<'a, Path>,
    },
}

#[repr(transparent)]
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct DbKeyYoke(Yoke<DbKey<'static>, StableBytes>);

impl DbKeyYoke {
    pub fn get<'a>(&'a self) -> &'a DbKey<'a> {
        self.0.get()
    }
}

impl<'a> DbKey<'a> {
    pub fn file_entry(path: impl AsRef<Path>) -> Result<Self, io::Error> {
        let path = path.as_ref();
        debug_assert!(!skip_serializing_path(path));
        let path = Cow::Owned(std::fs::canonicalize(path)?);
        Ok(Self::FileEntry { path })
    }

    // fn file_entry_prefix() -> Self {
    //     Self::FileEntry {
    //         path: Cow::Borrowed(Path::new("")),
    //     }
    // }

    pub fn music_dir_uuid_entry(path: &'a Path) -> Result<Self, io::Error> {
        debug_assert!(!skip_serializing_path(path));
        let path = if path.is_absolute() {
            Cow::Borrowed(path)
        } else {
            Cow::Owned(std::fs::canonicalize(path)?)
        };
        Ok(Self::MusicDirUuidEntry { path })
    }
    pub fn artist_entry(name: Cow<'a, str>, mbid: Uuid) -> Self {
        debug_assert!(!name.is_empty());
        debug_assert!(!mbid.is_nil());
        Self::ArtistEntry { name, mbid }
    }

    pub fn artist_name_prefix(name: Cow<'a, str>) -> Self {
        debug_assert!(!name.is_empty());
        Self::ArtistEntry {
            name,
            mbid: Uuid::nil(),
        }
    }

    pub fn artist_entry_prefix() -> Self {
        Self::ArtistEntry {
            name: Cow::Borrowed(""),
            mbid: Uuid::nil(),
        }
    }

    pub fn album_artist_entry(name: Cow<'a, str>, mbid: Uuid) -> Self {
        debug_assert!(!name.is_empty());
        debug_assert!(!mbid.is_nil());
        Self::AlbumArtistEntry { name, mbid }
    }

    pub fn album_artist_name_prefix(name: Cow<'a, str>) -> Self {
        debug_assert!(!name.is_empty());
        Self::AlbumArtistEntry {
            name,
            mbid: Uuid::nil(),
        }
    }

    pub fn album_artist_entry_prefix() -> Self {
        Self::AlbumArtistEntry {
            name: Cow::Borrowed(""),
            mbid: Uuid::nil(),
        }
    }

    pub fn artist_album_entry(mbid: Uuid, album: Cow<'a, str>, track_number: (u64, u64)) -> Self {
        debug_assert!(!mbid.is_nil());
        debug_assert!(!album.is_empty());
        debug_assert!(!skip_serializing_u64(&track_number.0));
        debug_assert!(!skip_serializing_u64(&track_number.1));

        Self::AritstAlbumEntry {
            mbid,
            album,
            disc_number: track_number.0,
            track_number: track_number.1,
        }
    }

    pub fn artist_album_mbid_prefix(mbid: Uuid) -> Self {
        debug_assert!(!mbid.is_nil());

        Self::AritstAlbumEntry {
            mbid,
            album: Cow::Borrowed(""),
            disc_number: u64::MAX,
            track_number: u64::MAX,
        }
    }

    pub fn album_entry(name: Cow<'a, str>, track_number: (u64, u64)) -> Self {
        debug_assert!(!name.is_empty());
        debug_assert!(!skip_serializing_u64(&track_number.0));
        debug_assert!(!skip_serializing_u64(&track_number.1));

        Self::AlbumEntry {
            name,
            disc_number: track_number.0,
            track_number: track_number.1,
        }
    }

    pub fn album_name_prefix(name: Cow<'a, str>) -> Self {
        debug_assert!(!name.is_empty());

        Self::AlbumEntry {
            name,
            disc_number: u64::MAX,
            track_number: u64::MAX,
        }
    }

    pub fn album_entry_prefix() -> Self {
        Self::AlbumEntry {
            name: Cow::Borrowed(""),
            disc_number: u64::MAX,
            track_number: u64::MAX,
        }
    }

    pub fn year_album_entry(year: i16, album: Cow<'a, str>, track_number: (u64, u64)) -> Self {
        debug_assert!(year != i16::MAX);
        debug_assert!(!album.is_empty());
        debug_assert!(!skip_serializing_u64(&track_number.0));
        debug_assert!(!skip_serializing_u64(&track_number.1));

        Self::YearAlbumEntry {
            year,
            album,
            disc_number: track_number.0,
            track_number: track_number.1,
        }
    }

    pub fn year_album_prefix(year: i16) -> Self {
        debug_assert!(year != i16::MAX);

        Self::YearAlbumEntry {
            year,
            album: Cow::Borrowed(""),
            disc_number: u64::MAX,
            track_number: u64::MAX,
        }
    }

    pub fn year_entry(year: i16) -> Self {
        debug_assert!(year != i16::MAX);

        Self::YearEntry { year }
    }

    pub fn year_entry_prefix() -> Self {
        Self::YearEntry { year: i16::MAX }
    }

    pub fn to_bytes(&self) -> Result<Bytes, io::Error> {
        match self {
            Self::FileEntry { path } => {
                if !skip_serializing_path(path) {
                    let mut bytes = BytesMut::from([0].as_slice());
                    bytes.extend_from_slice(path.as_os_str().as_encoded_bytes());
                    Ok(bytes.freeze())
                } else {
                    Ok(Bytes::from_static(&[0]))
                }
            }
            Self::ArtistEntry { name, mbid } => {
                if !name.is_empty() {
                    let mut bytes = BytesMut::from([1].as_slice());
                    bytes.extend_from_slice(name.as_bytes());
                    bytes.extend_from_slice(&[0]);
                    if !mbid.is_nil() {
                        bytes.extend_from_slice(mbid.as_bytes());
                    }
                    Ok(bytes.freeze())
                } else {
                    Ok(Bytes::from_static(&[1]))
                }
            }
            Self::AlbumArtistEntry { name, mbid } => {
                if !name.is_empty() {
                    let mut bytes = BytesMut::from([2].as_slice());
                    bytes.extend_from_slice(name.as_bytes());
                    bytes.extend_from_slice(&[0]);
                    if !mbid.is_nil() {
                        bytes.extend_from_slice(mbid.as_bytes());
                    }
                    Ok(bytes.freeze())
                } else {
                    Ok(Bytes::from_static(&[2]))
                }
            }
            Self::AlbumEntry {
                name,
                disc_number,
                track_number,
            } => {
                if !name.is_empty() {
                    let mut bytes = BytesMut::from([3].as_slice());
                    bytes.extend_from_slice(name.as_bytes());
                    bytes.extend_from_slice(&[0]);
                    if !skip_serializing_u64(disc_number) {
                        bytes.extend_from_slice(&disc_number.to_le_bytes());
                    }
                    if !skip_serializing_u64(track_number) {
                        bytes.extend_from_slice(&track_number.to_le_bytes());
                    }
                    Ok(bytes.freeze())
                } else {
                    Ok(Bytes::from_static(&[3]))
                }
            }
            Self::AritstAlbumEntry {
                mbid,
                album,
                disc_number,
                track_number,
            } => {
                if !mbid.is_nil() {
                    let mut bytes = [4; 17];
                    bytes[1..].copy_from_slice(mbid.as_bytes());
                    if !album.is_empty() {
                        let mut bytes = BytesMut::from(bytes.as_slice());
                        bytes.extend_from_slice(album.as_bytes());
                        bytes.extend_from_slice(&[0]);
                        if !skip_serializing_u64(disc_number) {
                            bytes.extend_from_slice(&disc_number.to_le_bytes());
                        }
                        if !skip_serializing_u64(track_number) {
                            bytes.extend_from_slice(&track_number.to_le_bytes());
                        }
                        Ok(bytes.freeze())
                    } else {
                        Ok(Bytes::from_owner(bytes))
                    }
                } else {
                    Ok(Bytes::from_static(&[4]))
                }
            }
            Self::YearAlbumEntry {
                year,
                album,
                disc_number,
                track_number,
            } => {
                if *year != i16::MAX {
                    let mut bytes = [5; 3];
                    bytes[1..].copy_from_slice(&year.to_le_bytes());
                    if !album.is_empty() {
                        let mut bytes = BytesMut::from(bytes.as_slice());
                        bytes.extend_from_slice(album.as_bytes());
                        bytes.extend_from_slice(&[0]);
                        if !skip_serializing_u64(disc_number) {
                            bytes.extend_from_slice(&disc_number.to_le_bytes());
                        }
                        if !skip_serializing_u64(track_number) {
                            bytes.extend_from_slice(&track_number.to_le_bytes());
                        }
                        Ok(bytes.freeze())
                    } else {
                        Ok(Bytes::from_owner(bytes))
                    }
                } else {
                    Ok(Bytes::from_static(&[5]))
                }
            }
            Self::YearEntry { year } => {
                if *year != i16::MAX {
                    let mut bytes = [6; 3];
                    bytes[1..].copy_from_slice(&year.to_le_bytes());
                    Ok(Bytes::from_owner(bytes))
                } else {
                    Ok(Bytes::from_static(&[6]))
                }
            }
            Self::MusicDirUuidEntry { path } => {
                if !skip_serializing_path(path) {
                    let mut bytes = BytesMut::from([7].as_slice());
                    bytes.extend_from_slice(path.as_os_str().as_encoded_bytes());
                    Ok(bytes.freeze())
                } else {
                    Ok(Bytes::from_static(&[7]))
                }
            }
        }
    }

    #[allow(unused_assignments)]
    fn from_bytes<'b>(mut bytes: &'b [u8]) -> Result<DbKey<'b>, io::Error> {
        let descriminent = bytes[0];
        bytes = &bytes[1..];

        fn from_utf8(bytes: &[u8]) -> Result<&str, io::Error> {
            std::str::from_utf8(bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
        }

        macro_rules! string {
            () => {{
                let end = memchr::memchr(0, bytes).ok_or_else(|| {
                    io::Error::new(io::ErrorKind::UnexpectedEof, "Couldn't find end to string")
                })?;
                let string = &bytes[..end];
                bytes = &bytes[end + 1..];
                Cow::Borrowed(from_utf8(string)?)
            }};
        }

        macro_rules! uuid {
            () => {{
                let uuid = Uuid::from_bytes(
                    *bytes
                        .get(..16)
                        .ok_or_else(|| {
                            io::Error::new(
                                io::ErrorKind::UnexpectedEof,
                                "Needed 16 bytes to decode UUID",
                            )
                        })?
                        .as_array::<16>()
                        .unwrap(),
                );
                bytes = &bytes[16..];
                uuid
            }};
        }

        macro_rules! u64 {
            () => {{
                let num = u64::from_le_bytes(
                    *bytes
                        .get(..8)
                        .ok_or_else(|| {
                            io::Error::new(
                                io::ErrorKind::UnexpectedEof,
                                "Needed 8 bytes to decode u64",
                            )
                        })?
                        .as_array::<8>()
                        .unwrap(),
                );
                bytes = &bytes[8..];
                num
            }};
        }

        macro_rules! i16 {
            () => {{
                let num = i16::from_le_bytes(
                    *bytes
                        .get(..2)
                        .ok_or_else(|| {
                            io::Error::new(
                                io::ErrorKind::UnexpectedEof,
                                "Needed 2 bytes to decode i16",
                            )
                        })?
                        .as_array::<2>()
                        .unwrap(),
                );
                bytes = &bytes[2..];
                num
            }};
        }

        match descriminent {
            0 => Ok(DbKey::FileEntry {
                path: Cow::Borrowed(Path::new(from_utf8(bytes)?)),
            }),
            1 => {
                let name = string!();
                let mbid = uuid!();
                Ok(DbKey::ArtistEntry { name, mbid })
            }
            2 => {
                let name = string!();
                let mbid = uuid!();
                Ok(DbKey::AlbumArtistEntry { name, mbid })
            }
            3 => {
                let name = string!();
                let disc_number = u64!();
                let track_number = u64!();
                Ok(DbKey::AlbumEntry {
                    name,
                    disc_number,
                    track_number,
                })
            }
            4 => {
                let mbid = uuid!();
                let album = string!();
                let disc_number = u64!();
                let track_number = u64!();
                Ok(DbKey::AritstAlbumEntry {
                    mbid,
                    album,
                    disc_number,
                    track_number,
                })
            }
            5 => {
                let year = i16!();
                let album = string!();
                let disc_number = u64!();
                let track_number = u64!();
                Ok(DbKey::YearAlbumEntry {
                    year,
                    album,
                    disc_number,
                    track_number,
                })
            }
            6 => {
                let year = i16!();
                Ok(DbKey::YearEntry { year })
            }
            7 => Ok(DbKey::MusicDirUuidEntry {
                path: Cow::Borrowed(Path::new(from_utf8(bytes)?)),
            }),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Unknwown db prefix discriminent",
            )),
        }
    }

    pub fn from_bytes_owned(bytes: Bytes) -> Result<DbKeyYoke, io::Error> {
        Ok(DbKeyYoke(Yoke::try_attach_to_cart(
            StableBytes(bytes),
            |bytes| Self::from_bytes(bytes),
        )?))
    }
}

impl AsRef<str> for DbKey<'_> {
    fn as_ref(&self) -> &str {
        match self {
            Self::FileEntry { path } | Self::MusicDirUuidEntry { path } => {
                path.to_str().unwrap_or("")
            }
            Self::ArtistEntry { name, .. } => name.as_ref(),
            Self::AlbumArtistEntry { name, .. } => name.as_ref(),
            Self::AlbumEntry { name, .. } => name.as_ref(),
            Self::AritstAlbumEntry { album, .. } => album.as_ref(),
            Self::YearAlbumEntry { album, .. } => album.as_ref(),
            Self::YearEntry { .. } => "",
        }
    }
}

impl AsRef<str> for DbKeyYoke {
    fn as_ref(&self) -> &str {
        self.get().as_ref()
    }
}
