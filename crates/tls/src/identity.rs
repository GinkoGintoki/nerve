//! Which server it is, short enough to be compared by eye.

use std::fmt;
use std::str::FromStr;

use rustls::pki_types::CertificateDer;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// The first 120 bits of the SHA-256 of a server's certificate, written like
/// `abcd-efgh-ijkl-mnop-qrst-uvwx`. Making another certificate with the same
/// identity would take 2^120 tries.
#[derive(Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Identity([u8; Identity::LETTERS]);

impl Identity {
    const LETTERS: usize = 24;
    /// Base32: five bits a letter. No 0 and 1, which look like o and l.
    const ALPHABET: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";

    pub fn of(certificate: &CertificateDer<'_>) -> Self {
        let hash = Sha256::digest(certificate);
        let mut letters = [0; Self::LETTERS];
        for (n, letter) in letters.iter_mut().enumerate() {
            let bit = n * 5;
            let two = u16::from_be_bytes([hash[bit / 8], hash[bit / 8 + 1]]);
            let five = (two >> (11 - bit % 8)) & 31;
            *letter = Self::ALPHABET[usize::from(five)];
        }
        Self(letters)
    }
}

impl fmt::Display for Identity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (n, letter) in self.0.iter().enumerate() {
            if n > 0 && n % 4 == 0 {
                f.write_str("-")?;
            }
            write!(f, "{}", char::from(*letter))?;
        }
        Ok(())
    }
}

impl fmt::Debug for Identity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Identity({self})")
    }
}

impl From<Identity> for String {
    fn from(identity: Identity) -> Self {
        identity.to_string()
    }
}

impl TryFrom<String> for Identity {
    type Error = NotAnInvite;

    fn try_from(text: String) -> Result<Self, NotAnInvite> {
        text.parse()
    }
}

impl FromStr for Identity {
    type Err = NotAnInvite;

    fn from_str(text: &str) -> Result<Self, NotAnInvite> {
        let letters: Vec<u8> = text
            .bytes()
            .filter(|b| !b.is_ascii_whitespace() && *b != b'-')
            .map(|b| b.to_ascii_lowercase())
            .collect();
        if !letters.iter().all(|b| Self::ALPHABET.contains(b)) {
            return Err(NotAnInvite);
        }
        letters.try_into().map(Self).map_err(|_| NotAnInvite)
    }
}

/// What was pasted has something after the code that isn't an identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NotAnInvite;

impl fmt::Display for NotAnInvite {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("this invite code isn't complete; copy all of it")
    }
}

impl std::error::Error for NotAnInvite {}

/// What the owner sends to a friend: the code, then which server it is for.
pub fn invite_text(code: &str, identity: Option<&Identity>) -> String {
    match identity {
        Some(identity) => format!("{code}-{identity}"),
        None => code.to_owned(),
    }
}

/// The code and the server's identity, if it's in there. Codes have no dash.
pub fn read_invite(text: &str) -> Result<(&str, Option<Identity>), NotAnInvite> {
    match text.trim().split_once('-') {
        Some((code, identity)) => Ok((code.trim(), Some(identity.parse()?))),
        None => Ok((text.trim(), None)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity(of: &[u8]) -> Identity {
        Identity::of(&CertificateDer::from(of))
    }

    #[test]
    fn it_is_the_start_of_the_hash() {
        // `printf nerve | sha256sum | xxd -r -p | base32 | head -c 24`
        let expected = include_str!("identity-of-nerve.txt").trim();
        assert_eq!(identity(b"nerve").to_string(), expected);
        assert_ne!(identity(b"nerve"), identity(b"nerves"));
    }

    #[test]
    fn what_is_shown_can_be_read_back() {
        let identity = identity(b"nerve");
        let shown = identity.to_string();
        assert_eq!(shown.len(), 29);
        assert_eq!(shown.parse(), Ok(identity.clone()));
        let sloppy = shown.replace('-', " ").to_uppercase();
        assert_eq!(sloppy.parse(), Ok(identity));
        assert_eq!(shown[1..].parse::<Identity>(), Err(NotAnInvite));
        assert_eq!(
            shown.replace('-', "0").parse::<Identity>(),
            Err(NotAnInvite)
        );
        assert_eq!("".parse::<Identity>(), Err(NotAnInvite));
    }

    #[test]
    fn invites_carry_it() {
        let identity = identity(b"nerve");
        let text = invite_text("p4hktykpjw", Some(&identity));
        let pasted = format!(" {text}\n");
        assert_eq!(read_invite(&pasted), Ok(("p4hktykpjw", Some(identity))));
        assert_eq!(read_invite(" p4hktykpjw "), Ok(("p4hktykpjw", None)));
        assert_eq!(invite_text("p4hktykpjw", None), "p4hktykpjw");
        // Half of it was copied.
        assert_eq!(read_invite(&text[..20]), Err(NotAnInvite));
        assert_eq!(read_invite("p4hktykpjw-"), Err(NotAnInvite));
    }
}
