//! Names and identifiers shared across the harness.

use std::borrow::Borrow;
use std::fmt;
use std::sync::{Arc, OnceLock};

use hmac::{Hmac, KeyInit, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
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

name!(
    /// Names someone work is done for, or by. The harness compares principals
    /// and never interprets them.
    Principal
);

impl Principal {
    /// Whoever runs the harness on this machine, until there's a way to log
    /// in: the only principal a frontend gives.
    pub const LOCAL: &str = "local";

    /// Returns [`Principal::LOCAL`].
    pub fn local() -> Self {
        Self::from(Self::LOCAL)
    }
}

impl Default for Principal {
    /// Returns the principal of calls made outside any export instance, which
    /// owns nothing.
    fn default() -> Self {
        Self::from("nobody")
    }
}

id!(
    /// Identifies an Activation Record.
    RecordId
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

// MARK: Instance ids

/// The version of [`InstanceId`]'s written form.
const INSTANCE_VERSION: u8 = 1;

/// How many bytes of the MAC an [`InstanceId`] keeps.
const INSTANCE_MAC: usize = 16;

/// Identifies an instance of a world, minted when a consumer instantiates
/// one, e.g. an image's exported world.
///
/// It's written `<version>-<uuid>-<mac>`, the MAC covering the other two
/// under a key this process holds, so an id that parses is one this process
/// generated. That catches an id altered on its way through middleware or a
/// server; the id isn't a secret, and holding one grants nothing. To anything
/// but the harness it's an opaque string.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct InstanceId {
    uuid: Uuid,
    mac: [u8; INSTANCE_MAC],
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum InstanceIdError {
    #[error("`{0}` is not an instance id")]
    Malformed(String),
    #[error("`{0}` is not an instance id this harness generated")]
    Unsigned(String),
}

impl InstanceId {
    /// Returns a new, time-ordered identifier.
    pub fn generate() -> Self {
        let uuid = Uuid::now_v7();
        Self {
            uuid,
            mac: Self::sign(uuid),
        }
    }

    #[inline]
    pub fn as_uuid(&self) -> Uuid {
        self.uuid
    }

    fn sign(uuid: Uuid) -> [u8; INSTANCE_MAC] {
        // Nothing outlives the process that generated its id, so neither
        // does the key.
        static KEY: OnceLock<[u8; 32]> = OnceLock::new();
        let key = KEY.get_or_init(|| {
            let mut key = [0; 32];
            getrandom::fill(&mut key).expect("the system has randomness");
            key
        });
        let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC takes a key of any length");
        mac.update(&[INSTANCE_VERSION]);
        mac.update(uuid.as_bytes());
        let digest = mac.finalize().into_bytes();
        std::array::from_fn(|index| digest[index])
    }
}

impl fmt::Display for InstanceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{INSTANCE_VERSION}-{}-", self.uuid)?;
        self.mac.iter().try_for_each(|byte| write!(f, "{byte:02x}"))
    }
}

impl fmt::Debug for InstanceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "InstanceId({self})")
    }
}

impl std::str::FromStr for InstanceId {
    type Err = InstanceIdError;

    fn from_str(source: &str) -> Result<Self, Self::Err> {
        let malformed = || InstanceIdError::Malformed(source.to_owned());
        let (version, rest) = source.split_once('-').ok_or_else(malformed)?;
        if version != INSTANCE_VERSION.to_string() {
            return Err(malformed());
        }
        let (uuid, _) = rest.rsplit_once('-').ok_or_else(malformed)?;
        let uuid: Uuid = uuid.parse().map_err(|_| malformed())?;
        let id = Self {
            uuid,
            mac: Self::sign(uuid),
        };
        // Compared as text, so there's one way to write each id.
        if id.to_string() != source {
            return Err(InstanceIdError::Unsigned(source.to_owned()));
        }
        Ok(id)
    }
}

impl Serialize for InstanceId {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for InstanceId {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

// MARK: Image hashes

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
    fn test_instance_id_round_trips_through_its_text() {
        let id = InstanceId::generate();
        assert_eq!(id.to_string().parse(), Ok(id));
        let json = serde_json::to_value(id).unwrap();
        assert_eq!(serde_json::from_value::<InstanceId>(json).unwrap(), id);
    }

    #[test]
    fn test_instance_id_rejects_text_it_didnt_sign() {
        let (ours, other) = (InstanceId::generate(), InstanceId::generate());
        let swapped = ours
            .to_string()
            .replace(&ours.as_uuid().to_string(), &other.as_uuid().to_string());
        assert_eq!(
            swapped.parse::<InstanceId>(),
            Err(InstanceIdError::Unsigned(swapped.clone()))
        );
        for malformed in [
            ours.as_uuid().to_string(),
            ours.to_string().replacen('1', "2", 1),
            String::new(),
        ] {
            assert_eq!(
                malformed.parse::<InstanceId>(),
                Err(InstanceIdError::Malformed(malformed.clone()))
            );
        }
        let upper = ours.to_string().to_uppercase();
        assert!(upper == ours.to_string() || upper.parse::<InstanceId>().is_err());
    }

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
