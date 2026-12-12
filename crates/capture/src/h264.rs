//! Encoded pictures as encoders hand them out (H.264 "Annex B"): a row of
//! parts, each behind a start code 0 0 1.

/// What a part is, from its first byte.
const FULL_PICTURE: u8 = 5;
const SEQUENCE_HEADER: u8 = 7;
const PICTURE_HEADER: u8 = 8;
const DELIMITER: u8 = 9;
const PADDING: u8 = 12;

fn kind(part: &[u8]) -> u8 {
    part.first().map_or(0, |b| b & 31)
}

/// The parts of `data`, without their start codes.
fn parts(data: &[u8]) -> Vec<&[u8]> {
    let mut parts = Vec::new();
    let mut start = None;
    let mut at = 0;
    while at + 3 <= data.len() {
        // A start code can only end in a 1, so most bytes allow a leap.
        match data[at + 2] {
            1 if data[at] == 0 && data[at + 1] == 0 => {
                if let Some(start) = start {
                    parts.push(&data[start..at]);
                }
                start = Some(at + 3);
                at += 3;
            }
            0 => at += 1,
            _ => at += 3,
        }
    }
    if let Some(start) = start {
        parts.push(&data[start..]);
    }
    // Zeros before the next start code belong to it, not to the part.
    for part in &mut parts {
        while let [rest @ .., 0] = part {
            *part = rest;
        }
    }
    parts.retain(|p| !p.is_empty());
    parts
}

/// The sequence and picture headers in `data`, ready to be put in front of a
/// picture.
pub fn headers(data: &[u8]) -> Vec<u8> {
    joined(
        parts(data)
            .into_iter()
            .filter(|p| matches!(kind(p), SEQUENCE_HEADER | PICTURE_HEADER)),
    )
}

/// A picture ready to be sent, and whether it's a full one, which viewers can
/// start with. Full ones get `headers` if the encoder left them out; padding
/// is dropped (some encoders fill up quiet moments with it).
pub fn ready_to_send(data: &[u8], headers: &[u8]) -> (Vec<u8>, bool) {
    let mut parts = parts(data);
    parts.retain(|p| !matches!(kind(p), DELIMITER | PADDING));
    let has = |wanted| parts.iter().any(|p| kind(p) == wanted);
    let full = has(FULL_PICTURE);
    if full && !(has(SEQUENCE_HEADER) && has(PICTURE_HEADER)) {
        parts.retain(|p| !matches!(kind(p), SEQUENCE_HEADER | PICTURE_HEADER));
        return ([headers, &joined(parts)].concat(), true);
    }
    (joined(parts), full)
}

fn joined<'a>(parts: impl IntoIterator<Item = &'a [u8]>) -> Vec<u8> {
    let mut data = Vec::new();
    for part in parts {
        data.extend([0, 0, 0, 1]);
        data.extend(part);
    }
    data
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEADERS: [u8; 13] = [0, 0, 0, 1, 0x67, 0x42, 0xe0, 0, 0, 1, 0x68, 0xce, 0x3c];

    #[test]
    fn parts_are_found_behind_long_and_short_start_codes() {
        let data = [
            0, 0, 0, 1, 0x67, 1, 0, 0, 1, 0x68, 0, 5, 0, 0, 0, 1, 0x65, 0,
        ];
        assert_eq!(parts(&data), [&[0x67, 1][..], &[0x68, 0, 5], &[0x65]]);
        assert!(parts(&[1, 2, 3]).is_empty());
        assert!(parts(&[]).is_empty());
        assert!(parts(&[0, 0, 1]).is_empty());
        // Every place a start code can have, as the search leaps.
        for before in 0..7 {
            let data = [&vec![9; before][..], &[0, 0, 1, 0x41, 7]].concat();
            assert_eq!(parts(&data), [[0x41, 7]], "after {before} bytes");
        }
    }

    #[test]
    fn full_pictures_always_carry_their_headers() {
        let headers = headers(&HEADERS);
        assert_eq!(
            headers,
            [0, 0, 0, 1, 0x67, 0x42, 0xe0, 0, 0, 0, 1, 0x68, 0xce, 0x3c]
        );
        let bare = [0, 0, 1, 0x65, 0x88];
        let (sent, full) = ready_to_send(&bare, &headers);
        assert!(full);
        assert_eq!(sent, [&headers[..], &[0, 0, 0, 1, 0x65, 0x88]].concat());
        // Its own headers win over the ones we remember.
        let own = [0, 0, 1, 0x67, 9, 0, 0, 1, 0x68, 9, 0, 0, 1, 0x65, 0x88];
        let (sent, full) = ready_to_send(&own, &headers);
        assert!(full);
        assert_eq!(parts(&sent), parts(&own));
    }

    #[test]
    fn other_pictures_lose_only_delimiters_and_padding() {
        let data = [
            0, 0, 0, 1, 9, 0x30, 0, 0, 1, 0x41, 0x9a, 0, 0, 1, 12, 0xff, 0xff, 0x80,
        ];
        let (sent, full) = ready_to_send(&data, &[1, 2, 3]);
        assert!(!full);
        assert_eq!(sent, [0, 0, 0, 1, 0x41, 0x9a]);
    }
}
