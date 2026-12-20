//! Names and identifiers shared across the harness.

use std::borrow::Borrow;
use std::fmt;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// The conventional name of an action's single output.
pub const OUT: &str = "out";

macro_rules! name {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(Arc<str>);

        impl $name {
            #[inline]
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl Borrow<str> for $name {
            fn borrow(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl From<&str> for $name {
            fn from(value: &str) -> Self {
                Self(value.into())
            }
        }

        impl From<String> for $name {
            fn from(value: String) -> Self {
                Self(value.into())
            }
        }

        impl From<&$name> for $name {
            fn from(value: &$name) -> Self {
                value.clone()
            }
        }
    };
}

macro_rules! id {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(Uuid);

        impl $name {
            /// Returns a new, time-ordered identifier.
            pub fn generate() -> Self {
                Self(Uuid::now_v7())
            }

            #[inline]
            pub fn as_uuid(&self) -> Uuid {
                self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.fmt(f)
            }
        }

        impl From<Uuid> for $name {
            fn from(value: Uuid) -> Self {
                Self(value)
            }
        }

        impl std::str::FromStr for $name {
            type Err = uuid::Error;

            fn from_str(text: &str) -> Result<Self, Self::Err> {
                text.parse().map(Self)
            }
        }
    };
}

name!(
    /// Identifies a node within a patch. Hooks and Terminal Actions are named
    /// by their node id.
    NodeId
);

name!(
    /// Names one of an action's outputs.
    OutputName
);

name!(
    /// Names a patch. Persisted records refer to patches by name.
    PatchName
);

id!(
    /// Identifies an Activation Record.
    RecordId
);

id!(
    /// Identifies an instance of a world, minted when a consumer
    /// instantiates one, e.g. an image's exported world.
    InstanceId
);

id!(
    /// Correlates calls made on behalf of one external conversation, such as
    /// a TUI chat. The harness carries it on Root Frames but never interprets
    /// it.
    SessionId
);

impl From<&NodeId> for OutputName {
    fn from(value: &NodeId) -> Self {
        Self(value.0.clone())
    }
}

/// Identifies a harness image by the SHA-256 of its content, written
/// `sha256:<hex>`.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ImageHash([u8; 32]);

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("`{0}` is not an image hash (`sha256:` and 64 hex digits)")]
pub struct ImageHashError(String);

impl ImageHash {
    #[inline]
    pub fn from_digest(digest: [u8; 32]) -> Self {
        Self(digest)
    }

    /// Returns the first and last four hex digits, e.g. `3f9c…e21a`, for
    /// messages.
    pub fn abbrev(&self) -> String {
        let hex = self.hex();
        format!("{}…{}", &hex[..4], &hex[hex.len() - 4..])
    }

    fn hex(&self) -> String {
        self.0.iter().map(|byte| format!("{byte:02x}")).collect()
    }
}

impl fmt::Display for ImageHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "sha256:{}", self.hex())
    }
}

impl fmt::Debug for ImageHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ImageHash({self})")
    }
}

impl std::str::FromStr for ImageHash {
    type Err = ImageHashError;

    fn from_str(source: &str) -> Result<Self, Self::Err> {
        let error = || ImageHashError(source.to_owned());
        let hex = source.strip_prefix("sha256:").ok_or_else(error)?;
        if hex.len() != 64 {
            return Err(error());
        }
        let mut digest = [0; 32];
        for (byte, pair) in digest.iter_mut().zip(hex.as_bytes().chunks(2)) {
            let pair = std::str::from_utf8(pair).map_err(|_| error())?;
            *byte = u8::from_str_radix(pair, 16).map_err(|_| error())?;
        }
        Ok(Self(digest))
    }
}

impl Serialize for ImageHash {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for ImageHash {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_image_hash_round_trips_through_its_text() {
        let hash = ImageHash::from_digest(std::array::from_fn(|index| index as u8 * 7));
        let text = hash.to_string();
        assert_eq!(text.len(), "sha256:".len() + 64);
        assert_eq!(text.parse::<ImageHash>().unwrap(), hash);
        assert_eq!(hash.abbrev(), format!("{}…{}", &text[7..11], &text[67..]));
    }

    #[test]
    fn test_image_hash_rejects_malformed_text() {
        assert!("sha256:abc".parse::<ImageHash>().is_err());
        assert!(
            format!("md5:{}", "0".repeat(64))
                .parse::<ImageHash>()
                .is_err()
        );
        assert!(
            format!("sha256:{}", "g".repeat(64))
                .parse::<ImageHash>()
                .is_err()
        );
    }
}
