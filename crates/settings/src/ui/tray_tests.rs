//! Tray menu windows on the shared headless platform: layout sizes, pointer and keyboard paths.
use super::*;
use slint::platform::Key;

fn render(window: &slint::Window, width: f32, height: f32, name: &str) -> Vec<slint::Rgb8Pixel> {
  use slint::Rgb8Pixel;
  let (width, height) = (width as u32, height as u32);
  window.request_redraw();
  let mut pixels = vec![Rgb8Pixel::default(); (width * height) as usize];
  SOFTWARE_WINDOW.with(|current| {
    current
      .borrow()
      .as_ref()
      .expect("headless renderer")
      .draw_if_needed(|renderer| {
        renderer.render(&mut pixels, width as usize);
      });
  });
  if let Some(directory) = std::env::var_os("FLINCH_SETTINGS_ERROR_PREVIEW_OUTPUT") {
    let directory = std::path::PathBuf::from(directory);
    std::fs::create_dir_all(&directory).expect("preview directory");
    let file = std::fs::File::create(directory.join(format!("{name}.png"))).expect("preview file");
    let mut encoder = png::Encoder::new(file, width, height);
    encoder.set_color(png::ColorType::Rgb);
    let bytes = pixels
      .iter()
      .flat_map(|p| [p.r, p.g, p.b])
      .collect::<Vec<_>>();
    encoder
      .write_header()
      .expect("PNG header")
      .write_image_data(&bytes)
      .expect("PNG pixels");
  }
  pixels
}

fn key(window: &slint::Window, key: Key) {
  let text: slint::SharedString = key.into();
  window.dispatch_event(slint::platform::WindowEvent::KeyPressed { text: text.clone() });
  window.dispatch_event(slint::platform::WindowEvent::KeyReleased { text });
}

fn hover(window: &slint::Window, x: f32, y: f32) {
  window.dispatch_event(slint::platform::WindowEvent::PointerMoved {
    position: slint::LogicalPosition::new(x, y),
  });
  slint::platform::update_timers_and_animations();
}

fn row(id: &str, label: &str, icon: &str, separator: bool, submenu: bool) -> TrayMenuRow {
  TrayMenuRow {
    id: id.into(),
    label: label.into(),
    detail: Default::default(),
    icon: icon.into(),
    separator,
    accent: false,
    submenu,
  }
}

/// Row tops: 4px padding, 32px rows, 9px separators before Recent Captures and Settings.
pub(super) fn menu_states() {
  let window = TrayMenuWindow::new().expect("headless component");
  let rows = vec![
    row("screenshot", "Take Screenshot", "camera", false, false),
    row("capture-edit", "Capture and Edit", "pencil", false, false),
    row("copy-text", "Scan Text", "type", false, false),
    row("record", "Start Recording", "record", false, false),
    row("recent", "Recent Captures", "history", true, true),
    row("hotkeys", "Hotkeys", "keyboard", true, false),
    row("settings", "Settings", "settings", false, false),
    row("quit", "Exit", "power", false, false),
  ];
  // The host measures labels before the window exists, so measuring must not wait for a paint.
  window.set_measure_text("Take Screenshot".into());
  let label = window.get_measured_width();
  assert!(label > 60.0, "{label}");
  window.set_measure_text("Take Screenshot, but longer".into());
  assert!(
    window.get_measured_width() > label,
    "measuring follows the text"
  );
  window.set_rows(ModelRc::new(VecModel::from(rows)));
  let (width, height) = (300.0, 4.0 + 8.0 * 32.0 + 2.0 * 9.0 + 4.0);
  window.set_menu_width(width);
  window.set_menu_height(height);
  window
    .window()
    .set_size(slint::LogicalSize::new(width, height));
  window.show().expect("offscreen component");
  // Until the host reveals it, the window shows only its surface and border.
  window.set_slide_y(8.0);
  let hidden = render(window.window(), width, height, "tray-menu-hidden");
  let surface = slint::Rgb8Pixel {
    r: 0x1c,
    g: 0x1c,
    b: 0x1f,
  };
  let label_area = |pixels: &[slint::Rgb8Pixel]| {
    (8..28)
      .flat_map(|y| (40..140).map(move |x| (y, x)))
      .filter(|(y, x)| pixels[y * width as usize + x] != surface)
      .count()
  };
  assert_eq!(label_area(&hidden), 0, "no content before the reveal");
  window.set_shown(true);
  let activated = Rc::new(RefCell::new(Vec::new()));
  let received = activated.clone();
  window.on_activate(move |id| received.borrow_mut().push(id.to_string()));
  let hovered = Rc::new(RefCell::new(Vec::new()));
  let received = hovered.clone();
  window.on_hover_row(move |index| received.borrow_mut().push(index));
  let submenus = Rc::new(RefCell::new(Vec::new()));
  let received = submenus.clone();
  window.on_open_submenu(move |index, keyboard| received.borrow_mut().push((index, keyboard)));
  let dismissed = Rc::new(Cell::new(0));
  let received = dismissed.clone();
  window.on_dismiss(move || received.set(received.get() + 1));
  let revealed = render(window.window(), width, height, "tray-menu");
  assert!(
    label_area(&revealed) > 20,
    "the first label is drawn once revealed"
  );
  assert_eq!(
    window.get_natural_height(),
    height,
    "the rows need exactly the height the host gives them"
  );

  hover(window.window(), 60.0, 4.0 + 32.0 + 16.0);
  assert_eq!(window.get_highlight(), 1, "hover highlights its row");
  hover(window.window(), 60.0, 141.0 + 16.0);
  assert_eq!(window.get_highlight(), 4);
  assert_eq!(
    hovered.borrow().last(),
    Some(&4),
    "hovering Recent Captures reports it"
  );
  crate::interaction_check::click(window.window(), 60.0, 141.0 + 16.0);
  assert_eq!(
    submenus.borrow_mut().drain(..).collect::<Vec<_>>(),
    [(4, false)]
  );
  crate::interaction_check::click(window.window(), 60.0, 4.0 + 16.0);
  for row in 5..8 {
    crate::interaction_check::click(window.window(), 60.0, 4.0 + row as f32 * 32.0 + 18.0 + 16.0);
  }
  assert_eq!(
    activated.borrow_mut().drain(..).collect::<Vec<_>>(),
    ["screenshot", "hotkeys", "settings", "quit"]
  );
  crate::interaction_check::click(window.window(), 60.0, 4.0 + 4.0 * 32.0 + 4.0);
  assert!(
    activated.borrow().is_empty() && submenus.borrow().is_empty(),
    "separators do nothing"
  );

  window.set_highlight(-1);
  window.invoke_focus_menu();
  key(window.window(), Key::DownArrow);
  assert_eq!(window.get_highlight(), 0, "Down starts at the top");
  key(window.window(), Key::UpArrow);
  assert_eq!(window.get_highlight(), 7, "Up wraps to Exit");
  key(window.window(), Key::DownArrow);
  assert_eq!(window.get_highlight(), 0, "Down wraps to the top");
  key(window.window(), Key::Return);
  assert_eq!(
    activated.borrow_mut().drain(..).collect::<Vec<_>>(),
    ["screenshot"]
  );
  key(window.window(), Key::RightArrow);
  assert!(submenus.borrow().is_empty(), "Right only opens submenus");
  window.set_highlight(4);
  render(window.window(), width, height, "tray-menu-keyboard");
  key(window.window(), Key::RightArrow);
  key(window.window(), Key::Return);
  assert_eq!(
    submenus.borrow_mut().drain(..).collect::<Vec<_>>(),
    [(4, true), (4, true)]
  );
  assert!(
    activated.borrow().is_empty(),
    "Recent Captures is not an action"
  );
  key(window.window(), Key::Escape);
  assert_eq!(dismissed.get(), 1, "Escape");

  window.hide().expect("hide");
}

pub(super) fn recent_states() {
  let window = TrayRecentWindow::new().expect("headless component");
  window.set_empty_label("No captures yet".into());
  window.set_copy_label("Copy".into());
  window.set_show_label("Show in Folder".into());
  window.set_folders(ModelRc::new(VecModel::from(vec![
    RecentFolder {
      label: "Open Screenshots Folder".into(),
      kind: "image".into(),
    },
    RecentFolder {
      label: "Open Videos Folder".into(),
      kind: "video".into(),
    },
  ])));
  window.set_show_all_label("Show All".into());
  let mut pixels = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(4, 4);
  for pixel in pixels.make_mut_slice() {
    *pixel = slint::Rgba8Pixel {
      r: 217,
      g: 47,
      b: 47,
      a: 255,
    };
  }
  let rows = vec![
    TrayRecentRow {
      name: "2026-11-08_14-32-05_Discord_screenshot.png".into(),
      time: "14:32".into(),
      kind: "image".into(),
      thumbnail: slint::Image::from_rgba8(pixels),
      has_thumbnail: true,
    },
    TrayRecentRow {
      name: "2026-11-08_14-20-11_Chrome_recording.mp4".into(),
      time: "14:20".into(),
      kind: "video".into(),
      thumbnail: slint::Image::default(),
      has_thumbnail: false,
    },
  ];
  window.set_rows(ModelRc::new(VecModel::from(rows)));
  let (width, height) = (
    window.get_menu_width(),
    4.0 + 2.0 * 52.0 + 9.0 + 3.0 * 32.0 + 4.0,
  );
  window.set_menu_height(height);
  window
    .window()
    .set_size(slint::LogicalSize::new(width, height));
  window.show().expect("offscreen component");
  window.set_shown(true);
  let acts = Rc::new(RefCell::new(Vec::new()));
  let received = acts.clone();
  window.on_act(move |index, action| received.borrow_mut().push((index, action.to_string())));
  let folders = Rc::new(RefCell::new(Vec::new()));
  let received = folders.clone();
  window.on_folder(move |kind| received.borrow_mut().push(kind.to_string()));
  let show_alls = Rc::new(Cell::new(0));
  let received = show_alls.clone();
  window.on_show_all(move || received.set(received.get() + 1));
  let backs = Rc::new(Cell::new(0));
  let received = backs.clone();
  window.on_back(move || received.set(received.get() + 1));
  let hovers = Rc::new(RefCell::new(Vec::new()));
  let received = hovers.clone();
  window.on_hovered(move |hovered| received.borrow_mut().push(hovered));
  render(window.window(), width, height, "tray-recent");
  assert_eq!(window.get_natural_height(), height, "capture rows");

  hover(window.window(), 120.0, 4.0 + 52.0 + 26.0);
  assert_eq!(window.get_highlight(), 1);
  assert!(
    hovers.borrow().contains(&true),
    "reaching a row reports the submenu as hovered"
  );
  render(window.window(), width, height, "tray-recent-hover");
  let copy_x = 4.0 + (width - 8.0) - 66.0 + 15.0; // the copy button
  crate::interaction_check::click(window.window(), copy_x, 4.0 + 52.0 + 26.0);
  crate::interaction_check::click(window.window(), copy_x + 32.0, 4.0 + 52.0 + 26.0);
  // The video row has no pin button: its slot does nothing.
  crate::interaction_check::click(window.window(), copy_x - 32.0, 4.0 + 52.0 + 26.0);
  crate::interaction_check::click(window.window(), 120.0, 4.0 + 26.0);
  assert_eq!(
    acts.borrow_mut().drain(..).collect::<Vec<_>>(),
    [
      (1, "copy".to_string()),
      (1, "show".into()),
      (1, "open".into()),
      (0, "open".into())
    ]
  );
  // The screenshot row pins.
  hover(window.window(), 120.0, 4.0 + 26.0);
  render(window.window(), width, height, "tray-recent-pin");
  crate::interaction_check::click(window.window(), copy_x - 32.0, 4.0 + 26.0);
  assert_eq!(
    acts.borrow_mut().drain(..).collect::<Vec<_>>(),
    [(0, "pin".to_string())]
  );
  crate::interaction_check::click(window.window(), 120.0, 4.0 + 104.0 + 9.0 + 16.0);
  assert_eq!(show_alls.get(), 1, "Show All row");
  crate::interaction_check::click(window.window(), 120.0, 4.0 + 104.0 + 9.0 + 32.0 + 16.0);
  crate::interaction_check::click(window.window(), 120.0, 4.0 + 104.0 + 9.0 + 64.0 + 16.0);
  assert_eq!(
    folders.borrow_mut().drain(..).collect::<Vec<_>>(),
    ["image", "video"]
  );

  window.set_highlight(-1);
  window.invoke_focus_menu();
  key(window.window(), Key::DownArrow);
  for _ in 0..4 {
    key(window.window(), Key::Tab);
    key(window.window(), Key::Return);
  }
  assert_eq!(
    acts.borrow_mut().drain(..).collect::<Vec<_>>(),
    [
      (0, "pin".to_string()),
      (0, "copy".into()),
      (0, "show".into()),
      (0, "open".into())
    ],
    "Tab cycles open, pin, copy and show on a highlighted screenshot"
  );
  key(window.window(), Key::DownArrow);
  for _ in 0..3 {
    key(window.window(), Key::Tab);
    key(window.window(), Key::Return);
  }
  key(window.window(), Key::Tab);
  key(window.window(), Key::Tab);
  key(window.window(), Key::Backtab);
  key(window.window(), Key::Return);
  key(window.window(), Key::Backtab);
  key(window.window(), Key::Return);
  assert_eq!(
    acts.borrow_mut().drain(..).collect::<Vec<_>>(),
    [
      (1, "copy".to_string()),
      (1, "show".into()),
      (1, "open".into()),
      (1, "copy".into()),
      (1, "open".into())
    ],
    "a recording has no pin part, forward or back"
  );
  key(window.window(), Key::UpArrow);
  key(window.window(), Key::UpArrow);
  assert_eq!(window.get_highlight(), 4, "Up wraps to the last folder row");
  assert_eq!(window.get_part(), 0, "moving rows returns to open");
  key(window.window(), Key::Tab);
  assert_eq!(window.get_part(), 0, "the folder row has no actions");
  key(window.window(), Key::Return);
  assert_eq!(folders.borrow_mut().pop().as_deref(), Some("video"));
  key(window.window(), Key::LeftArrow);
  key(window.window(), Key::Escape);
  assert_eq!(backs.get(), 2, "Left and Escape return to the menu");

  window.set_rows(ModelRc::new(VecModel::from(Vec::<TrayRecentRow>::new())));
  let empty = 4.0 + 36.0 + 9.0 + 3.0 * 32.0 + 4.0;
  window.set_menu_height(empty);
  window.set_highlight(-1);
  key(window.window(), Key::DownArrow);
  assert_eq!(
    window.get_highlight(),
    0,
    "with no captures Show All comes first"
  );
  key(window.window(), Key::Return);
  assert_eq!(show_alls.get(), 2);
  key(window.window(), Key::DownArrow);
  assert_eq!(window.get_highlight(), 1, "then the first folder row");
  key(window.window(), Key::Return);
  assert_eq!(folders.borrow_mut().pop().as_deref(), Some("image"));
  assert!(acts.borrow().is_empty());
  window
    .window()
    .set_size(slint::LogicalSize::new(width, empty));
  render(window.window(), width, empty, "tray-recent-empty");
  assert_eq!(window.get_natural_height(), empty, "the empty line");
  window.hide().expect("hide");
}

pub(super) fn choice_states() {
  let window = TrayChoiceWindow::new().expect("headless component");
  let choices = ["Off", "3 seconds", "5 seconds", "10 seconds"];
  window.set_choices(ModelRc::new(VecModel::from(
    choices
      .iter()
      .map(|choice| slint::SharedString::from(*choice))
      .collect::<Vec<_>>(),
  )));
  window.set_selected(2);
  let (width, height) = (180.0, 4.0 + 4.0 * 32.0 + 4.0);
  window.set_menu_width(width);
  window.set_menu_height(height);
  window
    .window()
    .set_size(slint::LogicalSize::new(width, height));
  window.show().expect("offscreen component");
  window.set_shown(true);
  let chosen = Rc::new(RefCell::new(Vec::new()));
  let received = chosen.clone();
  window.on_choose(move |index| received.borrow_mut().push(index));
  let backs = Rc::new(Cell::new(0));
  let received = backs.clone();
  window.on_back(move || received.set(received.get() + 1));
  let hovers = Rc::new(RefCell::new(Vec::new()));
  let received = hovers.clone();
  window.on_hovered(move |hovered| received.borrow_mut().push(hovered));
  render(window.window(), width, height, "tray-delay");
  assert_eq!(window.get_natural_height(), height, "one row per choice");

  hover(window.window(), 60.0, 4.0 + 32.0 + 16.0);
  assert_eq!(window.get_highlight(), 1);
  assert!(
    hovers.borrow().contains(&true),
    "reaching a row keeps the submenu"
  );
  render(window.window(), width, height, "tray-delay-hover");
  crate::interaction_check::click(window.window(), 60.0, 4.0 + 3.0 * 32.0 + 16.0);
  assert_eq!(chosen.borrow_mut().drain(..).collect::<Vec<_>>(), [3]);

  window.set_highlight(-1);
  window.invoke_focus_menu();
  key(window.window(), Key::UpArrow);
  assert_eq!(
    window.get_highlight(),
    3,
    "Up from nothing starts at the last choice"
  );
  key(window.window(), Key::DownArrow);
  assert_eq!(window.get_highlight(), 0, "Down wraps");
  key(window.window(), Key::Return);
  key(window.window(), Key::DownArrow);
  key(window.window(), Key::Space);
  assert_eq!(chosen.borrow_mut().drain(..).collect::<Vec<_>>(), [0, 1]);
  key(window.window(), Key::LeftArrow);
  key(window.window(), Key::Escape);
  assert_eq!(backs.get(), 2, "Left and Escape return to the menu");
  window.hide().expect("hide");
}

/// The Capture Delay row shows its current choice between the label and the chevron.
pub(super) fn delay_row_states() {
  let window = TrayMenuWindow::new().expect("headless component");
  let mut delay = row("delay", "Capture Delay", "timer", true, true);
  delay.detail = "3 seconds".into();
  window.set_rows(ModelRc::new(VecModel::from(vec![
    row("screenshot", "Take Screenshot", "camera", false, false),
    delay,
    row("recent", "Recent Captures", "history", false, true),
  ])));
  let (width, height) = (300.0, 4.0 + 3.0 * 32.0 + 9.0 + 4.0);
  window.set_menu_width(width);
  window.set_menu_height(height);
  window
    .window()
    .set_size(slint::LogicalSize::new(width, height));
  window.show().expect("offscreen component");
  window.set_shown(true);
  window.set_submenu_row(1);
  let pixels = render(window.window(), width, height, "tray-menu-delay");
  assert_eq!(window.get_natural_height(), height);
  let surface = slint::Rgb8Pixel {
    r: 0x1c,
    g: 0x1c,
    b: 0x1f,
  };
  // The detail sits right of the label, before the chevron, on the open row's highlight.
  let row_top = (4.0 + 32.0 + 9.0) as usize;
  let detail = (row_top + 10..row_top + 22)
    .flat_map(|y| (180..260).map(move |x| (y, x)))
    .filter(|(y, x)| {
      let pixel = pixels[y * width as usize + x];
      pixel != surface && pixel.r > 0x60
    })
    .count();
  assert!(detail > 10, "the current delay is drawn, got {detail}");
  window.hide().expect("hide");
}

/// A tile leaves the window once dragged far enough, once per press; Esc cancels and closes nothing,
/// and quick look's large picture drags the same way.
fn drag_out(window: &RecentCapturesWindow, left: f32, top: f32) {
  use slint::platform::{PointerEventButton, WindowEvent};
  let drags = Rc::new(RefCell::new(Vec::new()));
  let received = drags.clone();
  window.on_drag_out(move |index| received.borrow_mut().push(index));
  let cancels = Rc::new(Cell::new(0));
  let received = cancels.clone();
  window.on_drag_cancel(move || received.set(received.get() + 1));
  let button = |down: bool, x: f32, y: f32| {
    let position = slint::LogicalPosition::new(x, y);
    let button = PointerEventButton::Left;
    window.window().dispatch_event(if down {
      WindowEvent::PointerPressed { position, button }
    } else {
      WindowEvent::PointerReleased { position, button }
    });
  };
  let (x, y) = (left + 156.0 + 70.0, top + 110.0);
  window.set_selected(0);
  hover(window.window(), x, y);
  button(true, x, y);
  hover(window.window(), x + 5.0, y - 5.0);
  assert!(drags.borrow().is_empty(), "a shaky click is no drag");
  hover(window.window(), x + 9.0, y);
  hover(window.window(), x + 60.0, y + 200.0);
  assert_eq!(*drags.borrow(), [1], "one drag, of the pressed tile");
  assert_eq!(window.get_selected(), 1);
  assert!(window.get_dragging());
  crate::interaction_check::key(window.window(), Key::Escape.into());
  assert_eq!(cancels.get(), 1);
  assert!(window.window().is_visible(), "Esc only cancels the drag");
  // The host reports the end while the button is still down.
  window.set_dragging(false);
  hover(window.window(), x + 80.0, y + 200.0);
  assert_eq!(drags.borrow().len(), 1, "a cancelled drag does not restart");
  button(false, x + 80.0, y + 200.0);
  // The system's own drag takes the button's release; the next press still drags.
  button(true, x, y);
  hover(window.window(), x, y + 9.0);
  window.window().dispatch_event(WindowEvent::PointerExited);
  window.set_dragging(false);
  hover(window.window(), x, y);
  hover(window.window(), x + 40.0, y);
  assert_eq!(
    *drags.borrow(),
    [1, 1],
    "moving without the button drags nothing"
  );
  crate::interaction_check::key(window.window(), " ".into());
  assert!(window.get_peeking());
  let (x, y) = (left + 300.0, top + 150.0);
  hover(window.window(), x, y);
  button(true, x, y);
  hover(window.window(), x + 9.0, y);
  assert_eq!(*drags.borrow(), [1, 1, 1], "quick look drags its capture");
  window.set_dragging(false);
  button(false, x + 9.0, y);
  crate::interaction_check::key(window.window(), Key::Escape.into());
  assert!(!window.get_peeking());
}

/// A capture whose drive is not connected offers only its removal; the offer to add older captures
/// takes a yes or a no; and the host hears when the page scrolls.
fn away_and_older(
  window: &RecentCapturesWindow,
  tiles: &Rc<VecModel<RecentTile>>,
  left: f32,
  top: f32,
  acts: &Rc<RefCell<Vec<(i32, String)>>>,
) {
  let (width, height) = (window.get_panel_width(), window.get_panel_height());
  window.set_forget_label("Remove from History".into());
  let here = tiles.row_data(0).expect("a tile");
  tiles.set_row_data(
    0,
    RecentTile {
      away: true,
      time: "Drive not connected".into(),
      ..here.clone()
    },
  );
  let button_y = top + 6.0 + 5.0 + 2.0 + 14.0;
  let only = left + 146.0 - 6.0 - 5.0 - 2.0 - 14.0;
  hover(window.window(), left + 70.0, top + 110.0);
  hover(window.window(), only, button_y);
  crate::interaction_check::click(window.window(), only, button_y);
  assert_eq!(acts.borrow_mut().pop(), Some((0, "delete".to_string())));
  hover(window.window(), only - 28.0, button_y);
  crate::interaction_check::click(window.window(), only - 28.0, button_y);
  assert!(acts.borrow().is_empty(), "no other button is there");
  let answers = Rc::new(RefCell::new(Vec::new()));
  let received = answers.clone();
  window.on_offer_answered(move |add| received.borrow_mut().push(add));
  window.set_offer_label("Found 132 older captures in your save folders.".into());
  window.set_offer_add_label("Add to History".into());
  window.set_offer_no_label("No Thanks".into());
  render(window.window(), width, height, "history-older-and-away");
  // The panel ends 8 px from the window's edge and the bar 12 px before that; it is 50 px high.
  let bar_y = 8.0 + 34.0 + 8.0 + 25.0;
  crate::interaction_check::click(window.window(), width - 8.0 - 12.0 - 30.0, bar_y);
  let add = window.get_offer_add_label();
  assert_eq!(*answers.borrow(), [true], "{add}");
  let no = width - 8.0 - 12.0 - 150.0;
  crate::interaction_check::click(window.window(), no, bar_y);
  assert_eq!(*answers.borrow(), [true, false]);
  window.set_offer_label("".into());
  tiles.set_row_data(0, here);
  let moves = Rc::new(Cell::new(0));
  let received = moves.clone();
  window.on_view_moved(move || received.set(received.get() + 1));
  let rows = window.get_rows_height();
  window.set_rows_height(5000.0);
  let wheel = |delta_y: f32| {
    window
      .window()
      .dispatch_event(slint::platform::WindowEvent::PointerScrolled {
        position: slint::LogicalPosition::new(left + 300.0, top + 200.0),
        delta_x: 0.0,
        delta_y,
      });
    slint::platform::update_timers_and_animations();
  };
  wheel(-120.0);
  assert_eq!(window.get_content_scroll_y(), 120.0);
  assert!(moves.get() > 0, "the host moves the tiles along");
  wheel(120.0);
  window.set_rows_height(rows);
  slint::platform::update_timers_and_animations();
  window.set_selected(0);
  acts.borrow_mut().clear();
}

/// History: moving from a tile onto its buttons keeps them lit, so each one clicks; a click
/// chooses a tile and a double-click opens it; Ctrl+F searches and Space opens quick look.
pub(super) fn recent_captures_window() {
  let window = RecentCapturesWindow::new().expect("headless component");
  window
    .global::<crate::ui::Interaction>()
    .set_motion_enabled(false);
  let tile = |index: i32, name: &str, kind: &str, x: f32| RecentTile {
    index,
    away: false,
    entering: true,
    name: name.into(),
    time: "14:32".into(),
    kind: kind.into(),
    details: format!("{name} · 412 KB").into(),
    preview: slint::Image::default(),
    has_preview: false,
    x,
    y: 28.0,
  };
  let tiles = Rc::new(VecModel::from(vec![
    tile(0, "a.png", "image", 0.0),
    tile(1, "b.mp4", "video", 156.0),
  ]));
  window.set_tiles(ModelRc::from(tiles.clone()));
  window.set_tile_count(2);
  let all = tiles.clone();
  window.on_tile_at(move |index, _| {
    usize::try_from(index)
      .ok()
      .and_then(|index| all.row_data(index))
      .unwrap_or_default()
  });
  window.set_rows_height(28.0 + 136.0 + 12.0);
  window.set_headings(ModelRc::new(VecModel::from(vec![RecentHeading {
    label: "TODAY".into(),
    y: 0.0,
  }])));
  window.set_filters(ModelRc::new(VecModel::from(
    [
      ("All", "2"),
      ("Screenshots", "1"),
      ("Videos", "1"),
      ("GIFs", "0"),
    ]
    .map(|(label, count)| RecentFilter {
      label: label.into(),
      count: count.into(),
    })
    .to_vec(),
  )));
  window.set_window_title("History".into());
  window.set_count_label("2 captures".into());
  window.set_folders(ModelRc::new(VecModel::from(vec![
    RecentFolder {
      label: "Screenshots".into(),
      kind: "image".into(),
    },
    RecentFolder {
      label: "Videos".into(),
      kind: "video".into(),
    },
  ])));
  window.set_preview_key("Space".into());
  window.set_preview_label("Preview".into());
  window.set_open_label("Open".into());
  window.set_copy_label("Copy".into());
  window.set_show_label("Show in Folder".into());
  window.set_pin_label("Pin to Screen".into());
  window.set_delete_label("Delete".into());
  window.set_copy_tip("Copy (Ctrl+C)".into());
  window.set_pin_tip("Pin to Screen (P)".into());
  window.set_delete_tip("Delete (Del)".into());
  window.set_peek_hint("← → Browse · Enter Open · Esc Back".into());
  window.set_back_label("Back".into());
  window.set_search_placeholder("Search captures".into());
  let (width, height) = (window.get_panel_width(), window.get_panel_height());
  window
    .window()
    .set_size(slint::LogicalSize::new(width, height));
  window.show().expect("offscreen component");
  let acts = Rc::new(RefCell::new(Vec::new()));
  let received = acts.clone();
  window.on_act(move |index, action| received.borrow_mut().push((index, action.to_string())));
  let searches = Rc::new(RefCell::new(Vec::new()));
  let received = searches.clone();
  window.on_search_changed(move |query| received.borrow_mut().push(query.to_string()));
  let peeks = Rc::new(RefCell::new(Vec::new()));
  let received = peeks.clone();
  window.on_peek_requested(move |index| received.borrow_mut().push(index));
  let folders = Rc::new(RefCell::new(Vec::new()));
  let received = folders.clone();
  window.on_folder(move |kind| received.borrow_mut().push(kind.to_string()));
  // The panel starts after the 8 px padding, the 186 px sidebar and 8 px of spacing, below the
  // 34 px header and 8 px of spacing; tiles sit 16 px in and 8 px down. The picture is inset 6 px,
  // and the buttons are 28 px wide in a pill 5 px from the picture's top right corner.
  let (left, top) = (8.0 + 186.0 + 8.0 + 16.0, 8.0 + 34.0 + 8.0 + 8.0 + 28.0);
  let pill = |tile_x: f32, buttons: f32| left + tile_x + 146.0 - 6.0 - 5.0 - (buttons * 28.0 + 4.0);
  let button_y = top + 6.0 + 5.0 + 2.0 + 14.0;
  // The screenshot's pill: pin, copy, show, delete.
  hover(window.window(), left + 70.0, top + 40.0);
  let copy = pill(0.0, 4.0) + 2.0 + 28.0 + 14.0;
  hover(window.window(), copy, button_y);
  crate::interaction_check::click(window.window(), copy, button_y);
  // The recording's pill has no pin: copy, show, delete.
  let delete = pill(156.0, 3.0) + 2.0 + 2.0 * 28.0 + 14.0;
  hover(window.window(), left + 156.0 + 70.0, top + 40.0);
  hover(window.window(), delete, button_y);
  crate::interaction_check::click(window.window(), delete, button_y);
  assert_eq!(
    acts.borrow_mut().drain(..).collect::<Vec<_>>(),
    [(0, "copy".to_string()), (1, "delete".into())],
    "buttons stay clickable once the pointer reaches them"
  );
  render(window.window(), width, height, "history");
  // One click chooses; the footer then describes the tile.
  hover(window.window(), left + 70.0, top + 110.0);
  crate::interaction_check::click(window.window(), left + 70.0, top + 110.0);
  assert_eq!(window.get_selected(), 0);
  render(window.window(), width, height, "history-chosen");
  assert!(acts.borrow().is_empty(), "a single click only chooses");
  crate::interaction_check::click(window.window(), left + 70.0, top + 110.0);
  assert_eq!(
    acts.borrow_mut().drain(..).collect::<Vec<_>>(),
    [(0, "open".to_string())],
    "a double-click opens"
  );
  let key = |text: slint::SharedString| {
    window
      .window()
      .dispatch_event(slint::platform::WindowEvent::KeyPressed { text: text.clone() });
    window
      .window()
      .dispatch_event(slint::platform::WindowEvent::KeyReleased { text });
  };
  // Delete moves the chosen capture to the trash.
  key(slint::platform::Key::Delete.into());
  assert_eq!(acts.borrow_mut().pop(), Some((0, "delete".to_string())));
  away_and_older(&window, &tiles, left, top, &acts);
  drag_out(&window, left, top);
  slint::platform::update_timers_and_animations();
  assert!(acts.borrow().is_empty(), "a drag opens nothing");
  peeks.borrow_mut().clear();
  window.set_selected(0);
  // Space opens quick look on the chosen tile, the arrows move it, Esc closes it.
  key(" ".into());
  assert!(window.get_peeking());
  render(window.window(), width, height, "history-quick-look");
  key(slint::platform::Key::RightArrow.into());
  assert_eq!(window.get_selected(), 1);
  key(slint::platform::Key::Escape.into());
  assert!(!window.get_peeking());
  assert!(
    window.window().is_visible(),
    "Esc in quick look closes only quick look"
  );
  slint::platform::update_timers_and_animations();
  assert_eq!(*peeks.borrow(), [0, 1, -1]);
  // Ctrl+F puts the cursor in the header's search field.
  window
    .window()
    .dispatch_event(slint::platform::WindowEvent::KeyPressed {
      text: slint::platform::Key::Control.into(),
    });
  key("f".into());
  window
    .window()
    .dispatch_event(slint::platform::WindowEvent::KeyReleased {
      text: slint::platform::Key::Control.into(),
    });
  // Typing goes straight into the header's field.
  for letter in ["a", ".", "p"] {
    key(letter.into());
  }
  slint::platform::update_timers_and_animations();
  assert_eq!(window.get_query(), "a.p");
  assert_eq!(searches.borrow().last().map(String::as_str), Some("a.p"));
  render(window.window(), width, height, "history-search");
  // Esc clears the text, a second Esc leaves the field, a third closes nothing but the window.
  key(slint::platform::Key::Escape.into());
  assert_eq!(window.get_query(), "");
  key(slint::platform::Key::Escape.into());
  assert!(
    window.window().is_visible(),
    "leaving the field keeps the window"
  );
  // A click anywhere beside the field leaves it: the page, the sidebar's empty part, the footer
  // and the title bar. Space then previews instead of typing.
  let control_f = || {
    let control: slint::SharedString = slint::platform::Key::Control.into();
    window
      .window()
      .dispatch_event(slint::platform::WindowEvent::KeyPressed {
        text: control.clone(),
      });
    key("f".into());
    window
      .window()
      .dispatch_event(slint::platform::WindowEvent::KeyReleased { text: control });
  };
  for (place, x, y) in [
    ("page", left + 400.0, top + 300.0),
    ("sidebar", 100.0, 400.0),
    ("footer", 60.0, height - 16.0),
    ("title bar", 250.0, 25.0),
  ] {
    control_f();
    key("a".into());
    assert_eq!(window.get_query(), "a", "{place}");
    hover(window.window(), x, y);
    crate::interaction_check::click(window.window(), x, y);
    key(" ".into());
    assert_eq!(window.get_query(), "a", "{place}: the field kept the focus");
    assert!(window.get_peeking(), "{place}");
    key(slint::platform::Key::Escape.into());
    window.set_query("".into());
  }
  // Space previews the capture under the pointer, even with another one chosen.
  window.set_selected(0);
  hover(window.window(), left + 156.0 + 70.0, top + 110.0);
  key(" ".into());
  assert!(window.get_peeking());
  assert_eq!(window.get_selected(), 1);
  key(slint::platform::Key::Escape.into());
  // An icon names itself after a rest; from one to the next the name changes at once, above the
  // button near the window's bottom edge, and it goes away with the pointer.
  let tips = window.global::<crate::ui::Tips>();
  hover(window.window(), left + 70.0, top + 40.0);
  hover(window.window(), copy, button_y);
  slint::platform::update_timers_and_animations();
  assert!(!tips.get_shown(), "a passing pointer shows nothing");
  skip(600);
  assert!(tips.get_shown());
  assert_eq!(tips.get_text(), "Copy (Ctrl+C)");
  render(window.window(), width, height, "history-tip");
  hover(window.window(), copy + 28.0, button_y);
  slint::platform::update_timers_and_animations();
  assert_eq!(tips.get_text(), "Show in Folder");
  hover(window.window(), left + 400.0, top + 300.0);
  skip(600);
  assert!(!tips.get_shown());
  window.set_selected(0);
  key(" ".into());
  render(window.window(), width, height, "history-quick-look");
  // Its bar sits at the top of the page: the way back on the left, the actions on the right.
  let bar = 50.0 + 12.0 + 17.0;
  let end = width - 8.0 - 12.0 - 17.0;
  for (x, name) in [
    (left + 13.0, "Back"),
    (end - 126.0, "Copy (Ctrl+C)"),
    (end - 84.0, "Show in Folder"),
    (end - 42.0, "Pin to Screen (P)"),
    (end, "Delete (Del)"),
  ] {
    hover(window.window(), x, bar);
    skip(600);
    assert_eq!(tips.get_text(), name);
    assert!(tips.get_shown(), "{name}");
    render(window.window(), width, height, "history-quick-look-tip");
  }
  // A button keeps the keys with the page: after Copy, the arrows still browse.
  crate::interaction_check::click(window.window(), end - 126.0, bar);
  assert_eq!(acts.borrow_mut().pop(), Some((0, "copy".to_string())));
  key(slint::platform::Key::RightArrow.into());
  assert_eq!(window.get_selected(), 1);
  render(window.window(), width, height, "history-quick-look-video");
  // The title bar's close button closes the window, not quick look; the arrow goes back.
  let closes = Rc::new(Cell::new(0));
  let received = closes.clone();
  window.on_close_request(move || received.set(received.get() + 1));
  crate::interaction_check::click(window.window(), width - 25.0, 25.0);
  assert_eq!(closes.get(), 1);
  assert!(window.get_peeking());
  hover(window.window(), left + 13.0, bar);
  skip(600);
  assert!(tips.get_shown());
  crate::interaction_check::click(window.window(), left + 13.0, bar);
  skip(100);
  assert!(!window.get_peeking());
  assert!(!tips.get_shown(), "leaving quick look takes its tip along");
  // Typing a search goes back to the grid.
  key(" ".into());
  assert!(window.get_peeking());
  window.set_query("a".into());
  slint::platform::update_timers_and_animations();
  assert!(!window.get_peeking());
  window.set_query("".into());
  // Each save folder has its own link, from the right: Videos, then Screenshots.
  for x in [width - 40.0, width - 140.0] {
    hover(window.window(), x, height - 20.0);
    crate::interaction_check::click(window.window(), x, height - 20.0);
  }
  assert_eq!(*folders.borrow(), ["video", "image"]);
  // The wheel scrolls a long list, no further than its end.
  window.set_query("".into());
  window.set_rows_height(2000.0);
  render(window.window(), width, height, "history-long");
  let position = slint::LogicalPosition::new(left + 300.0, top + 200.0);
  window
    .window()
    .dispatch_event(slint::platform::WindowEvent::PointerScrolled {
      position,
      delta_x: 0.0,
      delta_y: -120.0,
    });
  assert_eq!(window.get_content_scroll_y(), 120.0);
  window
    .window()
    .dispatch_event(slint::platform::WindowEvent::PointerScrolled {
      position,
      delta_x: 0.0,
      delta_y: -100_000.0,
    });
  let end = window.get_content_scroll_y();
  assert!(end > 120.0 && end < 2000.0, "stops at the end, got {end}");
  window.hide().expect("hide");
}
