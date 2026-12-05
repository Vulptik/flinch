use super::*;

/// The sensitive parts of `line`, as text.
fn found(line: &str) -> Vec<String> {
  let text: Vec<char> = line.chars().collect();
  find(&text)
    .into_iter()
    .map(|range| text[range].iter().collect())
    .collect()
}

#[test]
fn contact_details_are_found_without_their_labels() {
  assert_eq!(
    found("Email: jane.doe+work@mail.example.com"),
    ["jane.doe+work@mail.example.com"]
  );
  assert_eq!(found("(jérôme@exemple.fr)"), ["jérôme@exemple.fr"]);
  assert_eq!(found("Call +33 6 12 34 56 78 today"), ["+33 6 12 34 56 78"]);
  assert_eq!(found("Tel. (555) 123-4567"), ["(555) 123-4567"]);
  assert_eq!(found("ext 555-1234"), ["555-1234"]);
  assert_eq!(found("06.12.34.56.78"), ["06.12.34.56.78"]);
  assert_eq!(found("+44 20 7946 0958"), ["+44 20 7946 0958"]);
}

#[test]
fn web_and_network_addresses_are_found() {
  assert_eq!(
    found("see https://example.org/reset?token=abc."),
    ["https://example.org/reset?token=abc"]
  );
  assert_eq!(found("www.flinch-demo.net"), ["www.flinch-demo.net"]);
  assert_eq!(found("Visit example.com/login now"), ["example.com/login"]);
  assert_eq!(
    found("bbc.co.uk and abc.net.au"),
    ["bbc.co.uk", "abc.net.au"]
  );
  assert_eq!(found("host 192.168.1.20:8080 up"), ["192.168.1.20:8080"]);
  assert_eq!(found("10.0.0.0/8"), ["10.0.0.0/8"]);
  assert_eq!(
    found("fe80::1 and [2001:db8::42]:443"),
    ["fe80::1", "[2001:db8::42]:443"]
  );
  assert_eq!(found("MAC 00:1A:2B:3C:4D:5E"), ["00:1A:2B:3C:4D:5E"]);
  assert_eq!(found("00-1a-2b-3c-4d-5e"), ["00-1a-2b-3c-4d-5e"]);
}

#[test]
fn numbers_and_secrets_are_found() {
  assert_eq!(
    found("Card 4111 1111 1111 1111 exp"),
    ["4111 1111 1111 1111"]
  );
  assert_eq!(found("Account 12345678"), ["12345678"]);
  // Eight digits in a row read as an identifier, even when they spell a date.
  assert_eq!(found("IMG_20261128.jpg"), ["20261128"]);
  assert_eq!(found("SSN 123-45-6789"), ["123-45-6789"]);
  assert_eq!(
    found("IBAN DE89 3704 0044 0532 0130 00 thanks"),
    ["DE89 3704 0044 0532 0130 00"]
  );
  assert_eq!(found("GB82WEST12345698765432"), ["GB82WEST12345698765432"]);
  assert_eq!(found("key AKIAIOSFODNN7EXAMPLE"), ["AKIAIOSFODNN7EXAMPLE"]);
  assert_eq!(
    found("id 550e8400-e29b-41d4-a716-446655440000"),
    ["550e8400-e29b-41d4-a716-446655440000"]
  );
  assert_eq!(
    found("ghp_16C7e42F292c6912E7710c838347Ae178B4a"),
    ["ghp_16C7e42F292c6912E7710c838347Ae178B4a"]
  );
  assert_eq!(
    found("eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dozjgNryP4J3jVmNHl0w5N"),
    ["eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dozjgNryP4J3jVmNHl0w5N"]
  );
}

#[test]
fn ordinary_interface_text_stays_readable() {
  for line in [
    "Capture and Edit",
    "Version 1.2.1 released 2026-11-28",
    "Due 28/11/2026 at 14:30:05",
    "Pi is 3.14159265",
    "Open main.rs, readme.md and jquery.min.js",
    "e.g. Node.js or archive.tar.gz",
    "std::io::Result and ab::cd",
    "release-notes-for-the-winter-update",
    "IMG_2026.jpg",
    "1 234 567 views",
    "Ctrl+Shift+B",
    "Total: 42 items, 1,299.00",
    "",
    "   ",
  ] {
    assert!(found(line).is_empty(), "{line}: {:?}", found(line));
  }
}

#[test]
fn nearby_matches_merge_and_stay_in_order() {
  assert_eq!(
    found("a@b.io 10.0.0.1 then 4111111111111111"),
    ["a@b.io", "10.0.0.1", "4111111111111111"]
  );
  // A phone run inside a URL is one cover.
  assert_eq!(
    found("https://x.io/call/0612345678"),
    ["https://x.io/call/0612345678"]
  );
  assert_eq!(merge(vec![4..9, 0..2, 1..3, 9..10]), [0..3, 4..10]);
}
