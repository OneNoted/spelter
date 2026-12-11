//! Physical names: what the cloud calls a resource.

use sha2::{Digest, Sha256};

use crate::error::{Error, Result};

const BASE32: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";

/// Lowercase base32 without padding.
pub(crate) fn base32(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len() * 8 / 5 + 1);
    let mut buffer = 0u32;
    let mut bits = 0;
    for &byte in bytes {
        buffer = (buffer << 8) | u32::from(byte);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            text.push(BASE32[((buffer >> bits) & 31) as usize] as char);
        }
    }
    if bits > 0 {
        text.push(BASE32[((buffer << (5 - bits)) & 31) as usize] as char);
    }
    text
}

fn from_hex(hex: &str) -> Vec<u8> {
    (0..hex.len() / 2)
        .filter_map(|index| u8::from_str_radix(hex.get(index * 2..index * 2 + 2)?, 16).ok())
        .collect()
}

/// A fresh instance ID: 16 random bytes as hex. One is generated when a
/// resource is created and again each time it is replaced.
pub(crate) fn new_instance_id() -> Result<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes)
        .map_err(|error| Error::msg(format!("could not read random bytes: {error}")))?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// How to shape a physical name for a service's naming rules.
#[derive(Clone, Debug)]
pub struct NameOptions {
    /// Longest name the service accepts.
    pub max_length: usize,
    /// How many characters of the instance ID end the name.
    pub suffix_length: usize,
    /// Replaces every character the service does not accept.
    pub delimiter: char,
    /// Lowercase the name, for services such as S3 that require it.
    pub lowercase: bool,
}

impl Default for NameOptions {
    fn default() -> Self {
        NameOptions {
            max_length: 64,
            suffix_length: 12,
            delimiter: '-',
            lowercase: false,
        }
    }
}

impl NameOptions {
    /// Lowercase names, as S3 buckets and DNS labels require.
    pub fn lowercase(mut self) -> Self {
        self.lowercase = true;
        self
    }

    /// Limit the length of the name.
    pub fn max_length(mut self, max_length: usize) -> Self {
        self.max_length = max_length;
        self
    }
}

/// `{stack}-{id}-{stage}-{suffix}`, where the suffix comes from the
/// instance ID.
///
/// The name is the same every time for one instance of a resource, so a
/// retried create finds what the first attempt made. It changes when the
/// resource is replaced, so the replacement can exist beside the original.
/// A name over the length limit keeps a hash of the full name next to the
/// suffix, so two long names never collapse into one.
pub fn physical_name(
    stack: &str,
    stage: &str,
    fqn: &str,
    instance_id: &str,
    options: &NameOptions,
) -> String {
    let delimiter = options.delimiter;
    let sanitize = |name: &str| -> String {
        name.chars()
            .map(|c| {
                if options.lowercase {
                    c.to_ascii_lowercase()
                } else {
                    c
                }
            })
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' {
                    c
                } else {
                    delimiter
                }
            })
            .collect()
    };
    let encoded = base32(&from_hex(instance_id));
    let suffix = &encoded[..options.suffix_length.min(encoded.len())];
    let prefix = format!("{stack}{delimiter}{fqn}{delimiter}{stage}{delimiter}");
    let name = format!("{prefix}{suffix}");
    if name.len() <= options.max_length {
        return sanitize(&name);
    }
    let hash = base32(&Sha256::digest(name.as_bytes()));
    let tail: String = format!("{}{suffix}", &hash[..8])
        .chars()
        .take(options.max_length)
        .collect();
    let keep = options.max_length - tail.len();
    let head: String = prefix.chars().take(keep).collect();
    sanitize(&format!("{head}{tail}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const INSTANCE: &str = "000102030405060708090a0b0c0d0e0f";

    #[test]
    fn base32_matches_rfc4648_lowercase() {
        assert_eq!(base32(b"foobar"), "mzxw6ytboi");
        assert_eq!(base32(b"f"), "my");
    }

    #[test]
    fn name_is_stack_id_stage_suffix() {
        let name = physical_name(
            "my-app",
            "dev_sam",
            "Uploads",
            INSTANCE,
            &NameOptions::default(),
        );
        assert_eq!(name, "my-app-Uploads-dev-sam-aaaqeayeauda");
    }

    #[test]
    fn lowercase_names_are_valid_bucket_names() {
        let options = NameOptions::default().lowercase().max_length(63);
        let name = physical_name("MyApp", "prod", "Api/Uploads", INSTANCE, &options);
        assert_eq!(name, "myapp-api-uploads-prod-aaaqeayeauda");
    }

    #[test]
    fn long_names_stay_distinct_and_within_the_limit() {
        let options = NameOptions::default().max_length(40);
        let long = "a-very-long-logical-id-for-a-task-role";
        let first = physical_name("app", "prod", &format!("{long}-one"), INSTANCE, &options);
        let second = physical_name("app", "prod", &format!("{long}-two"), INSTANCE, &options);
        assert_eq!(first.len(), 40);
        assert_eq!(second.len(), 40);
        assert_ne!(first, second);
    }
}
