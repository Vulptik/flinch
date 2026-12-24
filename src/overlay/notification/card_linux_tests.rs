use super::*;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

fn request(title: &str) -> NotificationRequest {
  NotificationRequest {
    title: title.into(),
    body: "capture.png".into(),
    thumbnail: None,
    click_action: None,
    play_sound: false,
    critical: false,
    completed: None,
    processing: None,
  }
}

fn card(request: NotificationRequest) -> Card {
  Card {
    request,
    duration: Duration::from_secs(4),
    position: NotificationPosition::BottomRight,
  }
}

fn processing(title: &str) -> (Card, Arc<AtomicBool>) {
  let done = Arc::new(AtomicBool::new(false));
  let request = NotificationRequest {
    completed: Some(done.clone()),
    processing: Some(ProcessingFeedback {
      started: Instant::now(),
      stage: Arc::new(AtomicU8::new(0)),
      labels: vec!["Preparing".into()],
    }),
    ..request(title)
  };
  (card(request), done)
}

fn shown(deck: &Deck) -> Option<&str> {
  deck.shown.as_ref().map(|card| card.request.title.as_str())
}

#[test]
fn cards_show_one_at_a_time_for_their_time() {
  let start = Instant::now();
  let mut deck = Deck::default();
  assert!(!deck.advance(start) && deck.idle());
  deck.add(card(request("first")));
  deck.add(card(request("second")));
  assert!(deck.advance(start));
  assert_eq!(shown(&deck), Some("first"));
  assert!(!deck.advance(start + Duration::from_millis(3999)));
  assert!(deck.advance(start + Duration::from_secs(4)));
  assert_eq!(shown(&deck), Some("second"));
  assert!(!deck.advance(start + Duration::from_secs(5)));
  assert!(deck.advance(start + Duration::from_secs(8)));
  assert!(deck.idle());
}

#[test]
fn processing_lets_others_go_first_and_ends_with_its_work() {
  let start = Instant::now();
  let mut deck = Deck::default();
  let (saving, saved) = processing("saving");
  let (other, _other_done) = processing("other");
  deck.add(saving);
  assert!(deck.advance(start));
  // It outlasts any duration, and another card like it waits.
  deck.add(other);
  assert!(!deck.advance(start + Duration::from_secs(600)));
  deck.add(card(request("capture")));
  assert!(deck.advance(start));
  assert_eq!(shown(&deck), Some("capture"));
  saved.store(true, Ordering::Release);
  assert!(deck.advance(start + Duration::from_secs(4)));
  assert_eq!(
    shown(&deck),
    Some("other"),
    "the finished one never returns"
  );
}

#[test]
fn a_full_deck_drops_routine_cards_before_failures() {
  let mut deck = Deck::default();
  deck.add(card(NotificationRequest {
    critical: true,
    ..request("failure")
  }));
  for index in 0..CAPACITY {
    deck.add(card(request(&index.to_string())));
  }
  assert_eq!(deck.waiting.len(), CAPACITY);
  let titles: Vec<_> = deck
    .waiting
    .iter()
    .map(|card| card.request.title.as_str())
    .collect();
  assert_eq!(titles[..2], ["failure", "1"]);
}

fn pixel(pixels: &[u8], x: usize, y: usize) -> [u8; 4] {
  let at = (y * WIDTH as usize + x) * 4;
  [pixels[at], pixels[at + 1], pixels[at + 2], pixels[at + 3]]
}

#[test]
fn a_card_shows_its_text_and_the_middle_of_its_picture() {
  let mut kit = canvas::Kit::new().unwrap();
  let mut rgba = Vec::new();
  for index in 0..96 * 48 {
    let middle = (24..72).contains(&(index % 96));
    rgba.extend(if middle {
      [0, 255, 0, 255]
    } else {
      [255, 0, 0, 255]
    });
  }
  let mut saved = request("Capture saved");
  saved.thumbnail = Some(ThumbnailImage {
    rgba,
    width: 96,
    height: 48,
  });
  let (pixels, size) = paint(&saved, "capture.png", &mut kit).unwrap();
  assert_eq!(size, (WIDTH, HEIGHT));
  assert_eq!(pixel(&pixels, 40, 38), [0, 255, 0, 255]);
  assert_eq!(
    pixel(&pixels, 17, 38),
    [0, 255, 0, 255],
    "cropped, not squeezed"
  );
  assert_eq!(pixel(&pixels, 0, 0)[3], 0, "the corner is round");
  let bright = |rows: std::ops::Range<usize>| {
    rows
      .flat_map(|y| (76..WIDTH as usize).map(move |x| (x, y)))
      .any(|(x, y)| pixel(&pixels, x, y)[0] > 150)
  };
  assert!(bright(14..36) && bright(40..62), "both lines are drawn");

  let (_, size) = paint(&saved, "  ", &mut kit).unwrap();
  assert_eq!(
    size,
    (WIDTH, SHORT_HEIGHT),
    "a title alone is one short row"
  );
  saved.thumbnail = saved.thumbnail.map(|picture| ThumbnailImage {
    rgba: Vec::new(),
    ..picture
  });
  assert!(paint(&saved, "capture.png", &mut kit).is_err());
}

/// Shows two cards on the X display and clicks one away. Run it on Xvfb (it moves the pointer):
/// `DISPLAY=:99 cargo test -p flinch --lib notification::card -- --ignored`. With
/// `FLINCH_CARD_HOLD` the last card stays that many seconds, for a screenshot.
#[test]
#[ignore = "shows windows and clicks on the X display (Xvfb)"]
fn cards_show_in_their_corner_and_leave_when_clicked() {
  let (connection, number) = x11rb::connect(None).unwrap();
  let root = connection.setup().roots[number].root;
  let cards = || {
    connection
      .query_tree(root)
      .unwrap()
      .reply()
      .unwrap()
      .children
      .into_iter()
      .filter_map(|window| {
        let place = connection.get_geometry(window).ok()?.reply().ok()?;
        (i32::from(place.width) == WIDTH).then_some((i32::from(place.x), i32::from(place.y)))
      })
      .collect::<Vec<_>>()
  };
  let mut clicked = card(request("Capture saved"));
  clicked.duration = Duration::from_secs(60);
  show(clicked).unwrap();
  let mut second = card(request("Second"));
  second.duration = Duration::from_secs(2);
  second.position = NotificationPosition::TopLeft;
  show(second).unwrap();
  let monitor = crate::monitors::list_monitors().into_iter().next().unwrap();
  let (right, bottom) = (
    monitor.x + monitor.width as i32,
    monitor.y + monitor.height as i32,
  );
  let expected = (right - WIDTH - 16, bottom - HEIGHT - 66);
  // A debug build takes a while to read the font.
  let until = |wanted: &[(i32, i32)]| {
    let started = Instant::now();
    while cards() != wanted && started.elapsed() < Duration::from_secs(10) {
      std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(cards(), wanted);
  };
  until(&[expected]);
  let hold = std::env::var("FLINCH_CARD_HOLD")
    .ok()
    .and_then(|seconds| seconds.parse().ok())
    .unwrap_or(0);
  std::thread::sleep(Duration::from_secs(hold));

  let status = std::process::Command::new("xdotool")
    .args(["mousemove", &(expected.0 + 100).to_string()])
    .args([&(expected.1 + 30).to_string(), "click", "1"])
    .status()
    .unwrap();
  assert!(status.success());
  until(&[(monitor.x + 16, monitor.y + 66)]);
  until(&[]);
}
