//! Input checks shared by the handlers. Each returns the cleaned-up value.

use nerve_proto::{
    CHANNEL_NAME_MAX, ChannelKind, DISPLAY_NAME_MAX, MESSAGE_MAX, PASSWORD_LEN, USERNAME_LEN,
};

use super::Error;

/// Lowercase `a-z`, `0-9`, `_` and `.`.
pub fn username(raw: &str) -> Result<String, Error> {
    let name = raw.trim().to_lowercase();
    let allowed = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '.';
    if USERNAME_LEN.contains(&name.chars().count()) && name.chars().all(allowed) {
        Ok(name)
    } else {
        Err(Error::bad_request(
            "invalid_username",
            format!(
                "usernames are {}-{} characters using a-z, 0-9, _ and .",
                USERNAME_LEN.start(),
                USERNAME_LEN.end()
            ),
        ))
    }
}

pub fn display_name(raw: &str) -> Result<String, Error> {
    let name = raw.trim();
    let len = name.chars().count();
    if (1..=DISPLAY_NAME_MAX).contains(&len) && !name.chars().any(char::is_control) {
        Ok(name.to_owned())
    } else {
        Err(Error::bad_request(
            "invalid_display_name",
            format!("display names are 1-{DISPLAY_NAME_MAX} characters on one line"),
        ))
    }
}

pub fn password(raw: &str) -> Result<(), Error> {
    if PASSWORD_LEN.contains(&raw.chars().count()) {
        Ok(())
    } else {
        Err(Error::bad_request(
            "invalid_password",
            format!(
                "passwords are {}-{} characters",
                PASSWORD_LEN.start(),
                PASSWORD_LEN.end()
            ),
        ))
    }
}

/// Text channel names are lowercase with dashes for spaces (`game-night`);
/// voice channel names are kept as typed (`Game Night`).
pub fn channel_name(raw: &str, kind: ChannelKind) -> Result<String, Error> {
    let trimmed = raw.trim();
    let name = match kind {
        ChannelKind::Text => trimmed
            .split_whitespace()
            .collect::<Vec<_>>()
            .join("-")
            .to_lowercase(),
        ChannelKind::Voice => trimmed.split_whitespace().collect::<Vec<_>>().join(" "),
    };
    let len = name.chars().count();
    if (1..=CHANNEL_NAME_MAX).contains(&len) && !name.chars().any(char::is_control) {
        Ok(name)
    } else {
        Err(Error::bad_request(
            "invalid_channel_name",
            format!("channel names are 1-{CHANNEL_NAME_MAX} characters"),
        ))
    }
}

/// Only a message with pictures may have no text.
pub fn message_content(raw: &str, has_pictures: bool) -> Result<String, Error> {
    let content = raw.trim();
    if content.is_empty() && !has_pictures {
        return Err(Error::bad_request("empty_message", "message is empty"));
    }
    if content.chars().count() > MESSAGE_MAX {
        return Err(Error::bad_request(
            "message_too_long",
            format!("messages are at most {MESSAGE_MAX} characters"),
        ));
    }
    Ok(content.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usernames_are_normalized_and_restricted() {
        assert_eq!(username("  Ginko_99 ").unwrap(), "ginko_99");
        assert!(username("a").is_err());
        assert!(username("has space").is_err());
        assert!(username("кириллица").is_err());
        assert!(username(&"x".repeat(33)).is_err());
    }

    #[test]
    fn display_names_allow_unicode_but_not_newlines() {
        assert_eq!(display_name(" Гинко ✨ ").unwrap(), "Гинко ✨");
        assert!(display_name("").is_err());
        assert!(display_name("two\nlines").is_err());
    }

    #[test]
    fn channel_names_follow_kind() {
        assert_eq!(
            channel_name(" Game  Night ", ChannelKind::Text).unwrap(),
            "game-night"
        );
        assert_eq!(
            channel_name(" Game  Night ", ChannelKind::Voice).unwrap(),
            "Game Night"
        );
        assert!(channel_name("   ", ChannelKind::Text).is_err());
    }

    #[test]
    fn message_limits_count_characters_not_bytes() {
        assert!(message_content("  ", false).is_err());
        assert_eq!(message_content("  ", true).unwrap(), "");
        for pictures in [false, true] {
            assert!(message_content(&"я".repeat(MESSAGE_MAX), pictures).is_ok());
            assert!(message_content(&"я".repeat(MESSAGE_MAX + 1), pictures).is_err());
        }
    }
}
