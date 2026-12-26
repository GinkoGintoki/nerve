//! Packs and signs the app's programs for a release; GitHub runs it.
//!
//! ```sh
//! sign-release new-key <file for the secret key>
//! NERVE_UPDATE_KEY=… sign-release pack <version> <folder> windows-x64=nerve.exe linux-x64=nerve …
//! ```

use std::path::Path;

use anyhow::{Context, bail, ensure};
use nerve_update::{PublicKey, SecretKey, Version, pack};

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args[..] {
        ["new-key", file] => {
            let key = SecretKey::new()?;
            let mut open = std::fs::OpenOptions::new();
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut open, 0o600);
            let mut file = open.write(true).create_new(true).open(file)?;
            std::io::Write::write_all(&mut file, key.to_hex().as_bytes())?;
            println!("{}", key.public().to_hex());
        }
        ["pack", version, out, ref programs @ ..] => {
            let key = std::env::var("NERVE_UPDATE_KEY").unwrap_or_default();
            let key = SecretKey::from_hex(&key).context("the secret NERVE_UPDATE_KEY")?;
            ensure!(
                key.public() == PublicKey::of_releases(),
                "NERVE_UPDATE_KEY doesn't belong to crates/update/public-key.txt: \
                 no app would accept this release"
            );
            let programs = programs
                .iter()
                .map(|p| {
                    p.split_once('=')
                        .map(|(name, file)| (name, Path::new(file)))
                })
                .collect::<Option<Vec<_>>>()
                .context("programs are given as platform=file")?;
            ensure!(!programs.is_empty(), "no programs");
            let version = Version::parse(version).context("the version")?;
            let protocol = nerve_proto::PROTOCOL_VERSION;
            let release = pack(version, protocol, &programs, &key, Path::new(out))?;
            for file in release.files.values() {
                println!("{}: {:.1} MB", file.name, file.size as f64 / 1e6);
            }
        }
        _ => bail!("see the top of sign-release.rs"),
    }
    Ok(())
}
