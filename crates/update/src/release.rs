//! What a release says about itself, and its signature.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;

use anyhow::{Context, bail, ensure};
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use flate2::Compression;
use flate2::write::GzEncoder;
use nerve_proto::SignedRelease;
use semver::Version;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// A release's [`SignedRelease`], next to the files it speaks of.
pub const UPDATE_FILE: &str = "update.json";

/// Signed along, so that nothing else signed with this key is ever taken for
/// a release.
const PURPOSE: &str = "nerve release 1\n";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Release {
    pub version: Version,
    /// The [`nerve_proto::PROTOCOL_VERSION`] it speaks: a server only hands
    /// out what can talk to it.
    pub protocol: u32,
    /// By [`crate::PLATFORM`].
    pub files: BTreeMap<String, ReleaseFile>,
}

/// The app for one kind of computer, packed with gzip.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseFile {
    pub name: String,
    pub size: u64,
    /// In hex, of the packed file.
    pub sha256: String,
}

impl ReleaseFile {
    pub fn check(&self, packed: &[u8]) -> anyhow::Result<()> {
        ensure!(
            packed.len() as u64 == self.size,
            "{} has {} bytes instead of {}",
            self.name,
            packed.len(),
            self.size
        );
        ensure!(
            hex::encode(Sha256::digest(packed)) == self.sha256,
            "{} is damaged",
            self.name
        );
        Ok(())
    }
}

/// Tells whether a release is ours.
#[derive(Clone)]
pub struct PublicKey(VerifyingKey);

impl PublicKey {
    /// The one of the releases on GitHub. Its counterpart is the secret
    /// `NERVE_UPDATE_KEY` there. Apps out there accept nothing else, so
    /// changing it means that everyone has to install Nerve by hand again.
    pub fn of_releases() -> Self {
        Self::from_hex(include_str!("../public-key.txt")).expect("tested")
    }

    fn from_hex(key: &str) -> anyhow::Result<Self> {
        let bytes: [u8; 32] = hex::decode(key.trim())?
            .try_into()
            .ok()
            .context("a key has 32 bytes")?;
        Ok(Self(VerifyingKey::from_bytes(&bytes)?))
    }

    /// The release, if it was signed with the key that belongs to this one.
    pub fn open(&self, signed: &SignedRelease) -> anyhow::Result<Release> {
        let signature = hex::decode(&signed.signature).context("reading the signature")?;
        let signature = Signature::from_slice(&signature).context("reading the signature")?;
        self.0
            .verify_strict(&to_sign(&signed.release), &signature)
            .context("the release isn't signed by Nerve")?;
        let release: Release =
            serde_json::from_str(&signed.release).context("reading the release")?;
        for file in release.files.values() {
            // They become names of files on the server.
            let fine = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '-');
            if !file.name.starts_with("nerve-") || !file.name.chars().all(fine) {
                bail!("{:?} can't be a file of a release", file.name);
            }
        }
        Ok(release)
    }
}

/// Signs releases.
pub struct SecretKey(SigningKey);

impl SecretKey {
    pub fn new() -> anyhow::Result<Self> {
        let mut seed = [0; 32];
        getrandom::fill(&mut seed)?;
        Ok(Self(SigningKey::from_bytes(&seed)))
    }

    pub fn from_hex(key: &str) -> anyhow::Result<Self> {
        let seed: [u8; 32] = hex::decode(key.trim())
            .ok()
            .and_then(|seed| seed.try_into().ok())
            .context("not a key")?;
        Ok(Self(SigningKey::from_bytes(&seed)))
    }

    pub fn to_hex(&self) -> String {
        hex::encode(self.0.to_bytes())
    }

    pub fn public(&self) -> PublicKey {
        PublicKey(self.0.verifying_key())
    }

    pub fn sign(&self, release: &Release) -> anyhow::Result<SignedRelease> {
        let release = serde_json::to_string(release)?;
        let signature = self.0.sign(&to_sign(&release));
        Ok(SignedRelease {
            release,
            signature: hex::encode(signature.to_bytes()),
        })
    }
}

impl PublicKey {
    pub fn to_hex(&self) -> String {
        hex::encode(self.0.to_bytes())
    }
}

impl PartialEq for PublicKey {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

fn to_sign(release: &str) -> Vec<u8> {
    [PURPOSE, release].concat().into_bytes()
}

/// Pack a release's programs (platform, file) into `out`, signed.
pub fn pack(
    version: Version,
    protocol: u32,
    programs: &[(&str, &Path)],
    key: &SecretKey,
    out: &Path,
) -> anyhow::Result<Release> {
    let mut files = BTreeMap::new();
    for (platform, program) in programs {
        let program =
            std::fs::read(program).with_context(|| format!("reading {}", program.display()))?;
        let mut packed = GzEncoder::new(Vec::new(), Compression::best());
        packed.write_all(&program)?;
        let packed = packed.finish()?;
        let name = format!("nerve-{version}-{platform}.gz");
        std::fs::write(out.join(&name), &packed)?;
        let file = ReleaseFile {
            name,
            size: packed.len() as u64,
            sha256: hex::encode(Sha256::digest(&packed)),
        };
        files.insert(platform.to_string(), file);
    }
    let release = Release {
        version,
        protocol,
        files,
    };
    let signed = key.sign(&release)?;
    // As everyone will see it: names, key and all.
    ensure!(key.public().open(&signed)? == release);
    std::fs::write(out.join(UPDATE_FILE), serde_json::to_vec_pretty(&signed)?)?;
    Ok(release)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release() -> Release {
        let file = ReleaseFile {
            name: "nerve-0.2.0-windows-x64.gz".into(),
            size: 3,
            sha256: hex::encode(Sha256::digest(b"abc")),
        };
        Release {
            version: Version::new(0, 2, 0),
            protocol: 1,
            files: [("windows-x64".to_owned(), file)].into(),
        }
    }

    #[test]
    fn only_what_we_signed_is_a_release() {
        let key = SecretKey::new().unwrap();
        let signed = key.sign(&release()).unwrap();
        assert_eq!(key.public().open(&signed).unwrap(), release());

        let mut changed = signed.clone();
        changed.release = changed.release.replace("0.2.0", "0.9.0");
        assert!(key.public().open(&changed).is_err());

        let stranger = SecretKey::new().unwrap();
        assert!(stranger.public().open(&signed).is_err());
        assert!(PublicKey::of_releases().open(&signed).is_err());

        let mut unsigned = signed;
        unsigned.signature.clear();
        assert!(key.public().open(&unsigned).is_err());
    }

    #[test]
    fn a_file_must_be_exactly_the_signed_one() {
        let file = &release().files["windows-x64"];
        file.check(b"abc").unwrap();
        assert!(file.check(b"abd").is_err());
        assert!(file.check(b"abcd").is_err());
    }

    #[test]
    fn files_stay_in_their_folder() {
        let key = SecretKey::new().unwrap();
        for name in ["../nerve", "nerve-/../x", "nerve-\\x", "session.json"] {
            let mut release = release();
            release.files.get_mut("windows-x64").unwrap().name = name.into();
            let signed = key.sign(&release).unwrap();
            assert!(key.public().open(&signed).is_err(), "{name}");
        }
    }

    #[test]
    fn keys_survive_being_written_down() {
        let key = SecretKey::new().unwrap();
        let again = SecretKey::from_hex(&format!("{}\n", key.to_hex())).unwrap();
        assert!(again.public() == key.public());
        assert!(SecretKey::from_hex("").is_err());
        PublicKey::of_releases();
    }
}
