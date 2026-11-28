//! Finds sensitive text in a read line for Redact Sensitive Text: contact details (emails,
//! phone numbers), web and network addresses (URLs, domains, IP and MAC addresses), and numbers
//! and secrets (card, account and other long numbers, IBANs, keys, tokens and hashes).
//!
//! Matching errs toward covering: OCR may misread a character, so the rules ask for shapes, not
//! checksums. Dates and short numbers are left readable. Ranges are character indices into the
//! line, merged and in order.

use std::net::{Ipv4Addr, Ipv6Addr};
use std::ops::Range;

/// Top-level domains common enough to match without a scheme. None is a common file extension,
/// so names such as `main.rs` or `jquery.min.js` stay readable.
const DOMAINS: &[&str] = &[
  "com", "net", "org", "io", "dev", "app", "ai", "co", "me", "info", "biz", "xyz", "gov", "edu",
  "tech", "cloud", "online", "site", "store", "shop", "blog", "page", "link", "live", "news",
  "email", "mail", "pro", "gg", "tv", "ly", "uk", "de", "fr", "es", "it", "nl", "eu", "ca", "au",
  "jp", "ch", "be", "se", "dk", "fi", "ie", "nz", "us",
];
/// Second levels under a country domain: `bbc.co.uk`, `abc.net.au`.
const SECOND_LEVELS: &[&str] = &["co", "com", "net", "org", "gov", "ac", "edu", "ne", "or"];
/// Characters stripped from either end of a word before it is checked.
const LEADING: &[char] = &['"', '\'', '(', '{', '<', '«', '“', '‘'];
const TRAILING: &[char] = &[
  '"', '\'', ')', '}', '>', '»', '”', '’', '.', ',', ';', ':', '!', '?',
];
/// Separators allowed between the digit groups of one number, such as `+33 (0)6 12-34.56/78`.
const NUMBER_SEPARATORS: &[char] = &[' ', '-', '.', '/', '(', ')'];
/// Separator characters allowed in a row between two digit groups.
const MAX_SEPARATOR_RUN: usize = 3;
/// Digits that make a number sensitive on their own: phones, cards, accounts and IDs.
const LONG_NUMBER_DIGITS: usize = 8;
const SECRET_LENGTH: usize = 16;
const SECRET_PART: usize = 8;

/// Sensitive character ranges in `text`, merged and in order.
pub(super) fn find(text: &[char]) -> Vec<Range<usize>> {
  let mut found = Vec::new();
  for word in words(text) {
    let word = trimmed(text, word);
    if word.is_empty() {
      continue;
    }
    let value: String = text[word.clone()].iter().collect();
    // Square brackets wrap IPv6 hosts, so they are only dropped when the bracketed form fails.
    let bare = value.trim_start_matches('[').trim_end_matches(']');
    if is_sensitive_word(&value) || is_sensitive_word(bare) {
      found.push(word);
    }
  }
  found.extend(numbers(text));
  found.extend(ibans(text));
  merge(found)
}

fn is_sensitive_word(value: &str) -> bool {
  !value.is_empty()
    && (is_email(value)
      || is_url(value)
      || is_domain(value)
      || is_ip(value)
      || is_mac(value)
      || is_secret(value))
}

/// Maximal runs of non-whitespace characters.
fn words(text: &[char]) -> Vec<Range<usize>> {
  let mut words = Vec::new();
  let mut start = None;
  for (at, character) in text.iter().enumerate() {
    match (character.is_whitespace(), start) {
      (false, None) => start = Some(at),
      (true, Some(from)) => {
        words.push(from..at);
        start = None;
      },
      _ => {},
    }
  }
  if let Some(from) = start {
    words.push(from..text.len());
  }
  words
}

fn trimmed(text: &[char], mut word: Range<usize>) -> Range<usize> {
  while word.start < word.end && LEADING.contains(&text[word.start]) {
    word.start += 1;
  }
  while word.start < word.end && TRAILING.contains(&text[word.end - 1]) {
    word.end -= 1;
  }
  word
}

fn is_email(value: &str) -> bool {
  let Some((local, domain)) = value.split_once('@') else {
    return false;
  };
  !local.is_empty()
    && local
      .chars()
      .all(|character| character.is_alphanumeric() || "._%+-".contains(character))
    && host_labels(domain).is_some()
}

/// A host's labels when it is a name with a letter-only top level: `mail.example.com`.
fn host_labels(host: &str) -> Option<Vec<&str>> {
  let labels: Vec<&str> = host.split('.').collect();
  let top = labels.last()?;
  let valid = labels.len() >= 2
    && top.len() >= 2
    && top.chars().all(char::is_alphabetic)
    && labels.iter().all(|label| {
      !label.is_empty()
        && !label.starts_with('-')
        && !label.ends_with('-')
        && label
          .chars()
          .all(|character| character.is_alphanumeric() || character == '-')
    });
  valid.then_some(labels)
}

fn is_url(value: &str) -> bool {
  let lower = value.to_lowercase();
  if let Some(rest) = lower.strip_prefix("www.") {
    return !rest.is_empty();
  }
  match lower.split_once("://") {
    Some((scheme, rest)) => {
      scheme.len() >= 2
        && scheme
          .chars()
          .all(|character| character.is_ascii_alphabetic() || "+.-".contains(character))
        && !rest.is_empty()
    },
    None => false,
  }
}

/// A domain without a scheme, optionally with a port and path: `example.com/login`.
fn is_domain(value: &str) -> bool {
  let host = value.split(['/', '?', '#']).next().unwrap_or(value);
  let host = match host.rsplit_once(':') {
    Some((name, port)) if !port.is_empty() && port.chars().all(|c| c.is_ascii_digit()) => name,
    _ => host,
  };
  let lower = host.to_lowercase();
  let Some(labels) = host_labels(&lower) else {
    return false;
  };
  let top = labels.last().copied().unwrap_or_default();
  let second = labels.iter().rev().nth(1).copied().unwrap_or_default();
  DOMAINS.contains(&top) || (top.len() == 2 && labels.len() >= 3 && SECOND_LEVELS.contains(&second))
}

/// IPv4 or IPv6, with an optional port or prefix length: `10.0.0.1:8080`, `[fe80::1]:443`.
fn is_ip(value: &str) -> bool {
  let address = value.split('/').next().unwrap_or(value);
  if let Some(inner) = address.strip_prefix('[') {
    let inner = inner.split(']').next().unwrap_or(inner);
    return is_ipv6(inner);
  }
  let v4 = match address.split_once(':') {
    Some((host, port)) if !port.contains(':') => {
      port.chars().all(|c| c.is_ascii_digit()).then_some(host)
    },
    Some(_) => None,
    None => Some(address),
  };
  v4.is_some_and(|host| host.parse::<Ipv4Addr>().is_ok()) || is_ipv6(address)
}

/// A parsable IPv6 address that does not look like a short code path such as `ab::cd`.
fn is_ipv6(value: &str) -> bool {
  let groups: Vec<&str> = value.split(':').filter(|group| !group.is_empty()).collect();
  value.parse::<Ipv6Addr>().is_ok()
    && value.matches(':').count() >= 2
    && (groups.len() >= 3 || groups.iter().any(|group| group.len() >= 3))
}

/// Six pairs of hex digits split by one kind of separator: `00:1A:2B:3C:4D:5E`.
fn is_mac(value: &str) -> bool {
  [':', '-'].into_iter().any(|separator| {
    let groups: Vec<&str> = value.split(separator).collect();
    groups.len() == 6
      && groups
        .iter()
        .all(|group| group.len() == 2 && group.chars().all(|c| c.is_ascii_hexdigit()))
  })
}

/// A key, token or hash: a long word with a part that mixes letters and digits, as in UUIDs, API
/// keys and JWTs. Names joined by hyphens or dates in file names never mix inside one part.
fn is_secret(value: &str) -> bool {
  value.chars().count() >= SECRET_LENGTH
    && value
      .chars()
      .all(|character| character.is_ascii_alphanumeric() || "-_+/=.~".contains(character))
    && value
      .split(['-', '_', '+', '/', '=', '.', '~'])
      .any(|part| {
        part.len() >= SECRET_PART
          && part.chars().any(|c| c.is_ascii_digit())
          && part.chars().any(|c| c.is_ascii_alphabetic())
      })
}

/// Phone, card, account and other long numbers, which often span spaces. A run is digit groups
/// joined by short separator runs, led by an optional `+` or `(`.
fn numbers(text: &[char]) -> Vec<Range<usize>> {
  let mut found = Vec::new();
  let mut at = 0;
  while at < text.len() {
    let lead = matches!(text[at], '+' | '(') && text.get(at + 1).is_some_and(char::is_ascii_digit);
    if !text[at].is_ascii_digit() && !lead {
      at += 1;
      continue;
    }
    let start = at;
    let plus = text[at] == '+';
    if lead {
      at += 1;
    }
    let mut groups = Vec::new();
    let mut separators = Vec::new();
    let mut end = at;
    loop {
      let digits = text[at..].iter().take_while(|c| c.is_ascii_digit()).count();
      if digits == 0 {
        break;
      }
      groups.push(digits);
      at += digits;
      end = at;
      let gap = text[at..]
        .iter()
        .take_while(|c| NUMBER_SEPARATORS.contains(c))
        .count();
      if gap == 0
        || gap > MAX_SEPARATOR_RUN
        || !text.get(at + gap).is_some_and(char::is_ascii_digit)
      {
        break;
      }
      separators.extend_from_slice(&text[at..at + gap]);
      at += gap;
    }
    let digits: usize = groups.iter().sum();
    let long = digits >= LONG_NUMBER_DIGITS
      && !is_date(&groups, &separators)
      && !is_decimal(&groups, &separators);
    // A local phone number such as `555-1234`.
    let local = groups == [3, 4] && matches!(separators[..], ['-' | ' ' | '.']);
    let sensitive = long || (plus && digits >= 7) || local;
    if sensitive {
      found.push(start..end);
    }
    at = end.max(start + 1);
  }
  found
}

/// Dates stay readable: `2026-11-28`, `28/11/2026`, `11.28.26`.
fn is_date(groups: &[usize], separators: &[char]) -> bool {
  let one_kind = separators.first().is_some_and(|first| {
    "-/.".contains(*first) && separators.iter().all(|separator| separator == first)
  });
  one_kind
    && separators.len() == 2
    && matches!(groups, [4, 1 | 2, 1 | 2] | [1 | 2, 1 | 2, 4] | [2, 2, 2])
}

/// A plain decimal such as `3.14159265` is not an identifier.
fn is_decimal(groups: &[usize], separators: &[char]) -> bool {
  groups.len() == 2 && separators == ['.']
}

/// IBANs: a country code, two check digits and up to 30 capitals or digits, written whole or in
/// groups of four. The checksum is not required, so one misread character still matches.
fn ibans(text: &[char]) -> Vec<Range<usize>> {
  let iban = |character: &char| character.is_ascii_uppercase() || character.is_ascii_digit();
  let mut found = Vec::new();
  let mut at = 0;
  while at + 4 <= text.len() {
    let starts = (at == 0 || !text[at - 1].is_alphanumeric())
      && text[at].is_ascii_uppercase()
      && text[at + 1].is_ascii_uppercase()
      && text[at + 2].is_ascii_digit()
      && text[at + 3].is_ascii_digit();
    if !starts {
      at += 1;
      continue;
    }
    let first = text[at..].iter().take_while(|c| iban(c)).count();
    let (mut end, mut length) = (at + first, first);
    // Further groups of up to four, each after one space and ending at a word break.
    while text.get(end) == Some(&' ') {
      let group = text[end + 1..].iter().take_while(|c| iban(c)).count();
      let after = text.get(end + 1 + group);
      if group == 0 || group > 4 || after.is_some_and(|c| c.is_alphanumeric()) {
        break;
      }
      end += 1 + group;
      length += group;
    }
    if (15..=34).contains(&length) {
      found.push(at..end);
      at = end;
    } else {
      at += 1;
    }
  }
  found
}

fn merge(mut ranges: Vec<Range<usize>>) -> Vec<Range<usize>> {
  ranges.sort_by_key(|range| (range.start, range.end));
  let mut merged: Vec<Range<usize>> = Vec::new();
  for range in ranges {
    match merged.last_mut() {
      Some(last) if range.start <= last.end => last.end = last.end.max(range.end),
      _ => merged.push(range),
    }
  }
  merged
}

#[cfg(test)]
#[path = "sensitive_tests.rs"]
mod tests;
