use crate::common::input::{
    MOUSE_BUTTON_BACK, MOUSE_BUTTON_FORWARD, MOUSE_BUTTON_LEFT, MOUSE_BUTTON_RIGHT,
    MOUSE_BUTTON_WHEEL, MOUSE_TYPE_DOWN, MOUSE_TYPE_MOVE, MOUSE_TYPE_MOVE_RELATIVE,
    MOUSE_TYPE_TRACKPAD, MOUSE_TYPE_UP,
};
use base::message_proto::{
    ControlKey, KeyEvent, KeyboardMode, Message, MouseEvent, PeerInfo, SwitchDisplay,
};
use hbb_common::tokio::{
    io::{AsyncRead, AsyncReadExt},
    sync::mpsc,
};
use std::{collections::BTreeMap, io};

const RECORD_SIZE: usize = 16;
const QUEUE_SIZE: usize = 64;
const NORMALIZED_MAX: i32 = 65535;
const RELATIVE_LIMIT: i32 = 10_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Event {
    Key(u16, bool),
    Relative(i32, i32),
    Absolute(i32, i32),
    Button(u16, bool),
    Scroll(i32, i32),
    Reset,
}

impl Event {
    fn decode(record: [u8; RECORD_SIZE]) -> Option<Self> {
        if &record[..4] != b"RDI1" {
            return None;
        }
        let code = u16::from_le_bytes([record[6], record[7]]);
        let a = i32::from_le_bytes([record[8], record[9], record[10], record[11]]);
        let b = i32::from_le_bytes([record[12], record[13], record[14], record[15]]);
        match (record[4], record[5], code, a, b) {
            (1, flag @ (0 | 1), code @ 1..=254, 0, 0) => Some(Self::Key(code, flag == 1)),
            (2, 0, 0, a, b) => Some(Self::Relative(a, b)),
            (3, 0, 0, a @ 0..=NORMALIZED_MAX, b @ 0..=NORMALIZED_MAX) => Some(Self::Absolute(a, b)),
            (4, flag @ (0 | 1), code @ 1..=5, 0, 0) => Some(Self::Button(code, flag == 1)),
            (5, 0, 0, a, 0) => Some(Self::Scroll(0, a)),
            (6, 0, 0, a, 0) => Some(Self::Scroll(a.checked_neg()?, 0)),
            (7, 0, 0, 0, 0) => Some(Self::Reset),
            _ => None,
        }
    }
}

pub(super) async fn read_events(
    mut reader: impl AsyncRead + Unpin,
    sender: mpsc::Sender<Event>,
) -> io::Result<()> {
    loop {
        let mut record = [0; RECORD_SIZE];
        reader.read_exact(&mut record).await?;
        let event = Event::decode(record).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "Invalid Sunshine input record")
        })?;
        // A permission or display change drops the receiver without interrupting video.
        // On overload do not drop an arbitrary event that might be a release.
        if let Err(mpsc::error::TrySendError::Full(_)) = sender.try_send(event) {
            return Err(io::Error::new(
                io::ErrorKind::Other,
                "Sunshine input queue is full",
            ));
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Display {
    index: i32,
    name: String,
    width: i32,
    height: i32,
}

impl Display {
    pub(super) fn from_peer(info: &PeerInfo, index: i32) -> Option<Self> {
        let display = info.displays.get(usize::try_from(index).ok()?)?;
        (info.platform == "Windows"
            && info.current_display == index
            && display.online
            && !display.name.is_empty()
            && display.x == 0
            && display.y == 0
            && display.width > 0
            && display.height > 0)
            .then(|| Self {
                index,
                name: display.name.clone(),
                width: display.width,
                height: display.height,
            })
    }

    pub(super) fn unchanged(&self, info: &PeerInfo) -> bool {
        // Standalone PeerInfo is a display inventory, not LoginResponse; it omits
        // the platform and its current_display is a legacy placeholder.
        usize::try_from(self.index)
            .ok()
            .and_then(|index| info.displays.get(index))
            .is_some_and(|display| {
                display.online
                    && display.x == 0
                    && display.y == 0
                    && display.name == self.name
                    && display.width == self.width
                    && display.height == self.height
            })
    }

    pub(super) fn matches_switch(&self, display: &SwitchDisplay) -> bool {
        (
            display.display,
            display.x,
            display.y,
            display.width,
            display.height,
        ) == (self.index, 0, 0, self.width, self.height)
    }

    pub(super) fn is_selected(&self, index: i32) -> bool {
        self.index == index
    }
}

pub(super) struct Input {
    pub(super) display: Display,
    pub(super) round: u32,
    receiver: mpsc::Receiver<Event>,
    held: Held,
}

impl Input {
    pub(super) fn new(display: Display, round: u32) -> (Self, mpsc::Sender<Event>) {
        let (sender, receiver) = mpsc::channel(QUEUE_SIZE);
        (
            Self {
                display,
                round,
                receiver,
                held: Held::default(),
            },
            sender,
        )
    }

    pub(super) async fn recv(input: &mut Option<Self>) -> Option<Event> {
        let Some(input) = input else {
            return std::future::pending().await;
        };
        // A closed local worker may leave buffered events; never replay that backlog.
        if input.receiver.is_closed() {
            return None;
        }
        let event = input.receiver.recv().await;
        if input.receiver.is_closed() {
            None
        } else {
            event
        }
    }

    pub(super) fn messages(&mut self, event: Event) -> Vec<Message> {
        self.held.apply(event, &self.display, |vk| {
            rdev::vk_to_scancode(u32::from(vk))
        })
    }

    pub(super) fn release(&mut self) -> Vec<Message> {
        self.held.release()
    }
}

#[derive(Default)]
struct Held {
    // Use the initial scan code for repeat and up, even if the keyboard layout changed.
    keys: BTreeMap<u16, u32>,
    buttons: u8,
}

impl Held {
    fn apply(
        &mut self,
        event: Event,
        display: &Display,
        scan: impl FnOnce(u16) -> u32,
    ) -> Vec<Message> {
        let msg = match event {
            Event::Reset => return self.release(),
            Event::Key(vk, down) => {
                let vk = match vk {
                    0x10 => 0xa0, // generic Shift, Control, Alt are their left variants
                    0x11 => 0xa2,
                    0x12 => 0xa4,
                    _ => vk,
                };
                let code = if down {
                    if let Some(code) = self.keys.get(&vk) {
                        *code
                    } else {
                        let code = scan(vk);
                        if code == 0 {
                            return Vec::new();
                        }
                        self.keys.insert(vk, code);
                        code
                    }
                } else if let Some(code) = self.keys.remove(&vk) {
                    code
                } else {
                    return Vec::new();
                };
                key(code, down)
            }
            Event::Button(button, down) => {
                let bit = 1 << (button - 1);
                if (self.buttons & bit != 0) == down {
                    return Vec::new();
                }
                self.buttons ^= bit;
                let modifiers = if down {
                    self.keys
                        .keys()
                        .filter_map(|vk| modifier(*vk))
                        .map(Into::into)
                        .collect()
                } else {
                    Vec::new()
                };
                mouse(button_mask(button, down), 0, 0, modifiers)
            }
            Event::Relative(x, y) => mouse(
                MOUSE_TYPE_MOVE_RELATIVE,
                x.clamp(-RELATIVE_LIMIT, RELATIVE_LIMIT),
                y.clamp(-RELATIVE_LIMIT, RELATIVE_LIMIT),
                Vec::new(),
            ),
            Event::Absolute(x, y) => mouse(
                MOUSE_TYPE_MOVE,
                pixel(x, display.width),
                pixel(y, display.height),
                Vec::new(),
            ),
            // Native Windows TRACKPAD path injects the exact y and negative x wheel units.
            Event::Scroll(x, y) => mouse(MOUSE_TYPE_TRACKPAD, x, y, Vec::new()),
        };
        vec![msg]
    }

    fn release(&mut self) -> Vec<Message> {
        let buttons = std::mem::take(&mut self.buttons);
        let keys = std::mem::take(&mut self.keys);
        let mut out: Vec<_> = (1..=5)
            .filter(|button| (buttons & (1 << (button - 1))) != 0)
            .map(|button| mouse(button_mask(button, false), 0, 0, Vec::new()))
            .collect();
        out.extend(keys.values().map(|code| key(*code, false)));
        out
    }
}

fn key(code: u32, down: bool) -> Message {
    let mut evt = KeyEvent {
        mode: KeyboardMode::Map.into(),
        down,
        ..Default::default()
    };
    evt.set_chr(code);
    let mut msg = Message::new();
    msg.set_key_event(evt);
    msg
}

fn mouse(
    mask: i32,
    x: i32,
    y: i32,
    modifiers: Vec<hbb_common::protobuf::EnumOrUnknown<ControlKey>>,
) -> Message {
    let mut msg = Message::new();
    msg.set_mouse_event(MouseEvent {
        mask,
        x,
        y,
        modifiers,
        ..Default::default()
    });
    msg
}

fn pixel(normalized: i32, size: i32) -> i32 {
    ((i64::from(normalized) * i64::from(size - 1) + i64::from(NORMALIZED_MAX / 2))
        / i64::from(NORMALIZED_MAX)) as i32
}

fn button_mask(button: u16, down: bool) -> i32 {
    let button = match button {
        1 => MOUSE_BUTTON_LEFT,
        2 => MOUSE_BUTTON_WHEEL,
        3 => MOUSE_BUTTON_RIGHT,
        4 => MOUSE_BUTTON_BACK,
        5 => MOUSE_BUTTON_FORWARD,
        _ => unreachable!("button already validated by RDI1 decoder"),
    };
    (button << 3) | if down { MOUSE_TYPE_DOWN } else { MOUSE_TYPE_UP }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base::message_proto::DisplayInfo;

    fn record(kind: u8, flags: u8, code: u16, a: i32, b: i32) -> [u8; RECORD_SIZE] {
        let mut value = *b"RDI1\0\0\0\0\0\0\0\0\0\0\0\0";
        value[4] = kind;
        value[5] = flags;
        value[6..8].copy_from_slice(&code.to_le_bytes());
        value[8..12].copy_from_slice(&a.to_le_bytes());
        value[12..16].copy_from_slice(&b.to_le_bytes());
        value
    }

    fn peer() -> PeerInfo {
        PeerInfo {
            platform: "Windows".into(),
            current_display: 1,
            displays: vec![
                DisplayInfo::new(),
                DisplayInfo {
                    name: "DISPLAY2".into(),
                    online: true,
                    width: 1920,
                    height: 1080,
                    ..Default::default()
                },
            ],
            ..Default::default()
        }
    }

    #[test]
    fn decodes_only_well_formed_fixed_records() {
        assert_eq!(
            Event::decode(record(1, 1, 0xa3, 0, 0)),
            Some(Event::Key(0xa3, true))
        );
        assert_eq!(
            Event::decode(record(2, 0, 0, -11, 12)),
            Some(Event::Relative(-11, 12))
        );
        assert_eq!(
            Event::decode(record(3, 0, 0, 0, 65535)),
            Some(Event::Absolute(0, 65535))
        );
        assert_eq!(
            Event::decode(record(4, 0, 5, 0, 0)),
            Some(Event::Button(5, false))
        );
        assert_eq!(
            Event::decode(record(5, 0, 0, -60, 0)),
            Some(Event::Scroll(0, -60))
        );
        assert_eq!(
            Event::decode(record(6, 0, 0, 120, 0)),
            Some(Event::Scroll(-120, 0))
        );
        assert_eq!(Event::decode(record(7, 0, 0, 0, 0)), Some(Event::Reset));
        let mut bad_magic = record(7, 0, 0, 0, 0);
        bad_magic[0] = b'Z';
        for invalid in [
            bad_magic,
            record(8, 0, 0, 0, 0),
            record(1, 0, 0, 0, 0),
            record(1, 0, 255, 0, 0),
            record(1, 2, 65, 0, 0),
            record(1, 1, 65, 1, 0),
            record(2, 1, 0, 1, 2),
            record(3, 0, 0, -1, 0),
            record(3, 0, 0, 0, 65536),
            record(4, 0, 6, 0, 0),
            record(5, 0, 0, 120, -1),
            record(6, 0, 0, i32::MIN, 0),
            record(7, 0, 1, 0, 0),
        ] {
            assert_eq!(Event::decode(invalid), None);
        }
    }

    #[test]
    fn binds_a_valid_windows_primary_and_checks_later_display_inventory() {
        let info = peer();
        let display = Display::from_peer(&info, 1).unwrap();
        assert!(Display::from_peer(&info, 0).is_none());
        let mut inventory = PeerInfo {
            displays: info.displays,
            ..Default::default()
        };
        assert!(display.unchanged(&inventory));
        inventory.displays[1].name = "DISPLAY3".into();
        assert!(!display.unchanged(&inventory));
        inventory.displays[1].online = false;
        assert!(!display.unchanged(&inventory));
        let mut switched = SwitchDisplay {
            display: 1,
            width: 1920,
            height: 1080,
            ..Default::default()
        };
        assert!(display.matches_switch(&switched));
        switched.width = 1280;
        assert!(!display.matches_switch(&switched));
    }

    #[test]
    fn maps_pixels_wheel_and_button_flags_to_native_mouse_events() {
        let display = Display::from_peer(&peer(), 1).unwrap();
        let mut held = Held::default();
        let output = held.apply(Event::Absolute(65535, 65535), &display, |_| 0);
        let mouse = output[0].mouse_event();
        assert_eq!(
            (mouse.mask, mouse.x, mouse.y),
            (MOUSE_TYPE_MOVE, 1919, 1079)
        );
        let output = held.apply(Event::Relative(i32::MIN, i32::MAX), &display, |_| 0);
        let mouse = output[0].mouse_event();
        assert_eq!(
            (mouse.mask, mouse.x, mouse.y),
            (MOUSE_TYPE_MOVE_RELATIVE, -10000, 10000)
        );
        let output = held.apply(Event::Scroll(120, 0), &display, |_| 0);
        assert_eq!(
            (output[0].mouse_event().mask, output[0].mouse_event().x),
            (MOUSE_TYPE_TRACKPAD, 120)
        );
        let output = held.apply(Event::Button(2, true), &display, |_| 0);
        assert_eq!(
            output[0].mouse_event().mask,
            (MOUSE_BUTTON_WHEEL << 3) | MOUSE_TYPE_DOWN
        );
        assert!(held
            .apply(Event::Button(2, true), &display, |_| 0)
            .is_empty());
        assert!(held
            .apply(Event::Button(5, false), &display, |_| 0)
            .is_empty());
    }

    #[test]
    fn reset_releases_only_held_input_and_preserves_scan_codes() {
        let display = Display::from_peer(&peer(), 1).unwrap();
        let mut held = Held::default();
        let down = held.apply(Event::Key(0xa3, true), &display, |_| 0xe01d);
        assert_eq!(down[0].key_event().mode.enum_value(), Ok(KeyboardMode::Map));
        assert!(down[0].key_event().down && !down[0].key_event().press);
        let repeated = held.apply(Event::Key(0xa3, true), &display, |_| 0);
        assert_eq!(repeated[0].key_event().chr(), 0xe01d);
        assert!(held
            .apply(Event::Key(0x45, false), &display, |_| 0x45)
            .is_empty());
        let click = held.apply(Event::Button(3, true), &display, |_| 0);
        assert!(click[0]
            .mouse_event()
            .modifiers
            .contains(&ControlKey::RControl.into()));
        let released = held.apply(Event::Reset, &display, |_| 0);
        assert_eq!(released.len(), 2);
        assert_eq!(
            released[0].mouse_event().mask,
            (MOUSE_BUTTON_RIGHT << 3) | MOUSE_TYPE_UP
        );
        assert_eq!(released[1].key_event().chr(), 0xe01d);
        assert!(!released[1].key_event().down);
        assert!(held.release().is_empty());
    }

    #[tokio::test]
    async fn rejects_partial_records_and_discards_closed_worker_backlog() {
        let raw = record(1, 1, 65, 0, 0);
        let (receiver, sender) = Input::new(Display::from_peer(&peer(), 1).unwrap(), 7);
        sender.try_send(Event::Reset).unwrap();
        assert_eq!(
            read_events(&raw[..RECORD_SIZE - 1], sender)
                .await
                .unwrap_err()
                .kind(),
            io::ErrorKind::UnexpectedEof
        );
        assert!(Input::recv(&mut Some(receiver)).await.is_none());
    }

    #[tokio::test]
    async fn queue_bounds_do_not_silently_drop_a_release() {
        let (receiver, sender) = Input::new(Display::from_peer(&peer(), 1).unwrap(), 7);
        for _ in 0..QUEUE_SIZE {
            sender.try_send(Event::Relative(1, 0)).unwrap();
        }
        let raw = record(1, 0, 65, 0, 0);
        assert_eq!(
            read_events(&raw[..], sender).await.unwrap_err().kind(),
            io::ErrorKind::Other
        );
        assert!(Input::recv(&mut Some(receiver)).await.is_none());
    }
}

fn modifier(vk: u16) -> Option<ControlKey> {
    match vk {
        0xa0 => Some(ControlKey::Shift),
        0xa1 => Some(ControlKey::RShift),
        0xa2 => Some(ControlKey::Control),
        0xa3 => Some(ControlKey::RControl),
        0xa4 => Some(ControlKey::Alt),
        0xa5 => Some(ControlKey::RAlt),
        0x5b => Some(ControlKey::Meta),
        0x5c => Some(ControlKey::RWin),
        _ => None,
    }
}
