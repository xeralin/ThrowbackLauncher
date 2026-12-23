use ring::digest;

use crate::key::{self, Key};

pub const SECRET: usize = 8;
pub const CODE_LIMIT: usize = 14;
const SYMBOLS: &[u8; 58] = b"123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";
const INVITE: u8 = 1;
const CHECK: usize = 2;

pub type Secret = [u8; SECRET];

pub fn invite(token: &[u8; 32], inviter: &Key) -> Secret {
    key::derive(token, &inviter.0)
}

fn plain(body: &[u8]) -> [u8; CHECK] {
    let sum = digest::digest(&digest::SHA256, body);
    [sum.as_ref()[0], sum.as_ref()[1]]
}

fn text(bytes: &[u8]) -> String {
    let mut digits: Vec<u8> = Vec::new();
    for byte in bytes {
        let mut carry = u32::from(*byte);
        for digit in &mut digits {
            carry += u32::from(*digit) << 8;
            *digit = (carry % 58) as u8;
            carry /= 58;
        }
        while carry > 0 {
            digits.push((carry % 58) as u8);
            carry /= 58;
        }
    }
    let digits = digits.iter().rev();
    digits
        .map(|digit| char::from(SYMBOLS[usize::from(*digit)]))
        .collect()
}

fn bytes(text: &str) -> Option<Vec<u8>> {
    let symbols: Vec<char> = text.chars().take(CODE_LIMIT + 1).collect();
    if symbols.len() > CODE_LIMIT {
        return None;
    }
    let mut reversed: Vec<u8> = Vec::new();
    for symbol in &symbols {
        let value = SYMBOLS
            .iter()
            .position(|known| char::from(*known) == *symbol)?;
        let mut carry = value as u32;
        for byte in &mut reversed {
            carry += u32::from(*byte) * 58;
            *byte = carry as u8;
            carry >>= 8;
        }
        while carry > 0 {
            reversed.push(carry as u8);
            carry >>= 8;
        }
    }
    Some(reversed.into_iter().rev().collect())
}

pub fn code(secret: &Secret) -> String {
    let mut body = vec![INVITE];
    body.extend_from_slice(secret);
    let check = plain(&body);
    body.extend_from_slice(&check);
    text(&body)
}

pub fn parse(text: &str) -> Option<Secret> {
    let bytes = bytes(text)?;
    let (body, check) = bytes.split_last_chunk::<CHECK>()?;
    let (&head, secret) = body.split_first()?;
    if head != INVITE || plain(body) != *check {
        return None;
    }
    secret.try_into().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: Secret = [1, 2, 3, 4, 5, 6, 7, 8];

    fn body(head: u8, secret: &[u8]) -> String {
        let mut body = vec![head];
        body.extend_from_slice(secret);
        let check = plain(&body);
        body.extend_from_slice(&check);
        text(&body)
    }

    #[test]
    fn every_code_has_fourteen_symbols_and_round_trips() {
        for secret in [KEY, [0; SECRET], [0xff; SECRET]] {
            let code = code(&secret);
            assert_eq!((code.len(), CODE_LIMIT), (14, 14));
            assert_eq!(parse(&code), Some(secret));
        }
        assert!(bytes(&"2".repeat(CODE_LIMIT)).is_some());
        assert_eq!(bytes(&"2".repeat(CODE_LIMIT + 1)), None);
    }

    #[test]
    fn case_matters() {
        let code = code(&KEY);
        assert_ne!(parse(&code.to_lowercase()), Some(KEY));
        assert_ne!(parse(&code.to_uppercase()), Some(KEY));
    }

    #[test]
    fn damaged_and_foreign_text_is_no_code() {
        let code = code(&KEY);
        assert_eq!(parse(""), None);
        assert_eq!(parse("hello there"), None);
        assert_eq!(parse(&code[..code.len() - 1]), None);
        assert_eq!(parse(&format!("{code}2")), None);
        assert_eq!(parse(&format!(" {}-{}", &code[..7], &code[7..])), None);
        let mut changed = code.into_bytes();
        changed[10] = if changed[10] == b'A' { b'B' } else { b'A' };
        assert_eq!(parse(&String::from_utf8(changed).unwrap()), None);
        assert_eq!(parse("U"), None);
        for head in [0, 2] {
            assert_eq!(parse(&body(head, &KEY)), None, "{head}");
        }
        assert_eq!(parse(&body(INVITE, &KEY[1..])), None);
    }
}
