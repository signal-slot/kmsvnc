use std::fs::OpenOptions;
use std::io::Write;

use anyhow::{Context, Result};
use input_linux::{
    AbsoluteAxis, AbsoluteInfo, AbsoluteInfoSetup, EventKind, InputId, Key, RelativeAxis,
    UInputHandle,
};

/// Virtual absolute mouse backed by uinput.
///
/// Unlike the touchscreen, this gives the target a real pointer: the cursor
/// follows the VNC pointer, and the middle and right buttons and the scroll
/// wheel work. Absolute axes plus mouse buttons (and no touch button) make
/// udev and libinput treat it as a mouse, like a VM's USB tablet.
pub struct VirtualMouse {
    handle: UInputHandle<std::fs::File>,
    state: PointerState,
}

/// What the target has been told so far, to send only changes.
struct PointerState {
    buttons: u8,
    last_x: u16,
    last_y: u16,
}

/// RFB button-mask bits for the three buttons, in order left, middle, right.
const BUTTONS: [(u8, u16); 3] = [(1 << 0, BTN_LEFT), (1 << 1, BTN_MIDDLE), (1 << 2, BTN_RIGHT)];
/// RFB "buttons" 4-7 are wheel steps: up, down, left, right.
const WHEEL: [(u8, u16, i32); 4] = [
    (1 << 3, REL_WHEEL, 1),
    (1 << 4, REL_WHEEL, -1),
    (1 << 5, REL_HWHEEL, -1),
    (1 << 6, REL_HWHEEL, 1),
];

impl VirtualMouse {
    pub fn new(width: u32, height: u32) -> Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/uinput")
            .context("Cannot open /dev/uinput. Ensure the user has permission (try: sudo usermod -aG input $USER)")?;

        let handle = UInputHandle::new(file);
        handle.set_evbit(EventKind::Key).context("set EV_KEY")?;
        handle.set_evbit(EventKind::Absolute).context("set EV_ABS")?;
        handle.set_evbit(EventKind::Relative).context("set EV_REL")?;
        for key in [Key::ButtonLeft, Key::ButtonMiddle, Key::ButtonRight] {
            handle.set_keybit(key).context("set mouse button")?;
        }
        handle.set_absbit(AbsoluteAxis::X).context("set ABS_X")?;
        handle.set_absbit(AbsoluteAxis::Y).context("set ABS_Y")?;
        handle
            .set_relbit(RelativeAxis::Wheel)
            .context("set REL_WHEEL")?;
        handle
            .set_relbit(RelativeAxis::HorizontalWheel)
            .context("set REL_HWHEEL")?;

        let id = InputId {
            bustype: 0x06, // BUS_VIRTUAL
            vendor: 0x1234,
            product: 0x5679,
            version: 1,
        };
        let axis = |axis, size: u32| AbsoluteInfoSetup {
            axis,
            info: AbsoluteInfo {
                value: 0,
                minimum: 0,
                maximum: size as i32 - 1,
                fuzz: 0,
                flat: 0,
                resolution: 0,
            },
        };
        let abs = [axis(AbsoluteAxis::X, width), axis(AbsoluteAxis::Y, height)];

        handle
            .create(&id, b"kmsvnc-mouse", 0, &abs)
            .context("create uinput mouse device")?;

        tracing::info!("Created virtual mouse ({}x{})", width, height);

        // Give udev time to create the device node
        std::thread::sleep(std::time::Duration::from_millis(100));

        Ok(Self {
            handle,
            state: PointerState::new(),
        })
    }

    /// Process a VNC PointerEvent.
    pub fn handle_pointer(&mut self, button_mask: u8, x: u16, y: u16) -> Result<()> {
        let events: Vec<_> = self
            .state
            .events(button_mask, x, y)
            .into_iter()
            .map(|(type_, code, value)| make_event(type_, code, value))
            .collect();
        if events.is_empty() {
            return Ok(());
        }
        // write_all: a plain write() may write only part of the events.
        let bytes = unsafe {
            std::slice::from_raw_parts(events.as_ptr() as *const u8, std::mem::size_of_val(&events[..]))
        };
        self.handle
            .as_inner()
            .write_all(bytes)
            .context("write mouse events to uinput")
    }
}

impl PointerState {
    fn new() -> Self {
        Self {
            buttons: 0,
            last_x: u16::MAX,
            last_y: u16::MAX,
        }
    }

    /// Input events (type, code, value) for a VNC PointerEvent: move, then
    /// button changes, then wheel steps, then SYN_REPORT. Empty if nothing changed.
    fn events(&mut self, button_mask: u8, x: u16, y: u16) -> Vec<(u16, u16, i32)> {
        let mut events = Vec::with_capacity(8);
        if x != self.last_x || y != self.last_y {
            events.push((EV_ABS, ABS_X, x as i32));
            events.push((EV_ABS, ABS_Y, y as i32));
            self.last_x = x;
            self.last_y = y;
        }
        for (bit, code) in BUTTONS {
            if (button_mask ^ self.buttons) & bit != 0 {
                events.push((EV_KEY, code, (button_mask & bit != 0) as i32));
            }
        }
        // A wheel step is a press and release of buttons 4-7: act on the press.
        let pressed = button_mask & !self.buttons;
        for (bit, code, value) in WHEEL {
            if pressed & bit != 0 {
                events.push((EV_REL, code, value));
            }
        }
        self.buttons = button_mask;

        if !events.is_empty() {
            events.push((EV_SYN, SYN_REPORT, 0));
        }
        events
    }
}

impl Drop for VirtualMouse {
    fn drop(&mut self) {
        if let Err(e) = self.handle.dev_destroy() {
            tracing::warn!("Failed to destroy mouse device: {e}");
        }
    }
}

const EV_SYN: u16 = input_linux::sys::EV_SYN as u16;
const EV_KEY: u16 = input_linux::sys::EV_KEY as u16;
const EV_REL: u16 = input_linux::sys::EV_REL as u16;
const EV_ABS: u16 = input_linux::sys::EV_ABS as u16;
const SYN_REPORT: u16 = input_linux::sys::SYN_REPORT as u16;
const BTN_LEFT: u16 = input_linux::sys::BTN_LEFT as u16;
const BTN_MIDDLE: u16 = input_linux::sys::BTN_MIDDLE as u16;
const BTN_RIGHT: u16 = input_linux::sys::BTN_RIGHT as u16;
const ABS_X: u16 = input_linux::sys::ABS_X as u16;
const ABS_Y: u16 = input_linux::sys::ABS_Y as u16;
const REL_WHEEL: u16 = input_linux::sys::REL_WHEEL as u16;
const REL_HWHEEL: u16 = input_linux::sys::REL_HWHEEL as u16;

fn make_event(type_: u16, code: u16, value: i32) -> input_linux::sys::input_event {
    let mut ev: input_linux::sys::input_event = unsafe { std::mem::zeroed() };
    ev.type_ = type_;
    ev.code = code;
    ev.value = value;
    ev
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn move_click_right_click_and_scroll() {
        let mut s = PointerState::new();
        // Move only.
        assert_eq!(
            s.events(0, 10, 20),
            vec![(EV_ABS, ABS_X, 10), (EV_ABS, ABS_Y, 20), (EV_SYN, SYN_REPORT, 0)]
        );
        // Same position, nothing pressed: nothing to send.
        assert!(s.events(0, 10, 20).is_empty());
        // Left press and release in place.
        assert_eq!(s.events(1, 10, 20), vec![(EV_KEY, BTN_LEFT, 1), (EV_SYN, SYN_REPORT, 0)]);
        assert_eq!(s.events(0, 10, 20), vec![(EV_KEY, BTN_LEFT, 0), (EV_SYN, SYN_REPORT, 0)]);
        // Right click (mask bit 2).
        assert_eq!(s.events(4, 10, 20), vec![(EV_KEY, BTN_RIGHT, 1), (EV_SYN, SYN_REPORT, 0)]);
        assert_eq!(s.events(0, 10, 20), vec![(EV_KEY, BTN_RIGHT, 0), (EV_SYN, SYN_REPORT, 0)]);
        // Wheel down: press and release of button 5 is one step.
        assert_eq!(s.events(16, 10, 20), vec![(EV_REL, REL_WHEEL, -1), (EV_SYN, SYN_REPORT, 0)]);
        assert!(s.events(0, 10, 20).is_empty());
        // Drag with the left button held.
        s.events(1, 10, 20);
        assert_eq!(
            s.events(1, 30, 40),
            vec![(EV_ABS, ABS_X, 30), (EV_ABS, ABS_Y, 40), (EV_SYN, SYN_REPORT, 0)]
        );
    }
}
