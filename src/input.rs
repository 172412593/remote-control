use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
    KEYEVENTF_KEYUP, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN,
    MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE,
    MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL,
    MOUSEINPUT, MapVirtualKeyW, SendInput,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, SM_CXSCREEN, SM_CXVIRTUALSCREEN, SM_CYSCREEN, SM_CYVIRTUALSCREEN,
    SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};

const JS_CODE_TO_VK: &[(&str, u16)] = &[
    ("Backspace", 0x08),
    ("Tab", 0x09),
    ("Enter", 0x0D),
    ("Escape", 0x1B),
    ("Space", 0x20),
    ("PageUp", 0x21),
    ("PageDown", 0x22),
    ("End", 0x23),
    ("Home", 0x24),
    ("ArrowLeft", 0x25),
    ("ArrowUp", 0x26),
    ("ArrowRight", 0x27),
    ("ArrowDown", 0x28),
    ("Insert", 0x2D),
    ("Delete", 0x2E),
    ("ShiftLeft", 0xA0),
    ("ShiftRight", 0xA1),
    ("ControlLeft", 0xA2),
    ("ControlRight", 0xA3),
    ("AltLeft", 0xA4),
    ("AltRight", 0xA5),
    ("MetaLeft", 0x5B),
    ("MetaRight", 0x5C),
    ("CapsLock", 0x14),
    ("NumLock", 0x90),
    ("ScrollLock", 0x91),
    ("Semicolon", 0xBA),
    ("Equal", 0xBB),
    ("Comma", 0xBC),
    ("Minus", 0xBD),
    ("Period", 0xBE),
    ("Slash", 0xBF),
    ("Backquote", 0xC0),
    ("BracketLeft", 0xDB),
    ("Backslash", 0xDC),
    ("BracketRight", 0xDD),
    ("Quote", 0xDE),
    ("NumpadEnter", 0x0D),
];

const EXTENDED_KEYS: &[u16] = &[
    0x21, 0x22, 0x23, 0x24, 0x25, 0x26, 0x27, 0x28, 0x2D, 0x2E, 0x5B, 0x5C, 0xA3, 0xA5, 0x6F,
];

fn is_extended_key(code: &str, vk: u16) -> bool {
    // Enter and NumpadEnter share a virtual-key value, but the keypad key is
    // distinguished by the E0/extended flag. The same distinction matters for
    // right Alt (AltGr) on many international layouts.
    code == "NumpadEnter" || EXTENDED_KEYS.contains(&vk)
}

#[derive(Debug)]
pub struct InputController {
    monitor: Mutex<InputMonitor>,
    codes: HashMap<String, u16>,
}

#[derive(Clone, Copy, Debug)]
pub struct InputMonitor {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl InputController {
    pub fn new() -> Arc<Self> {
        let mut codes = HashMap::new();
        for &(code, vk) in JS_CODE_TO_VK {
            codes.insert(code.to_owned(), vk);
        }
        for ch in 'A'..='Z' {
            codes.insert(format!("Key{ch}"), ch as u16);
        }
        for ch in '0'..='9' {
            codes.insert(format!("Digit{ch}"), ch as u16);
        }
        for n in 0..=9 {
            codes.insert(format!("Numpad{n}"), 0x60 + n);
        }
        for n in 1..=12 {
            codes.insert(format!("F{n}"), 0x6F + n);
        }
        codes.extend([
            ("NumpadMultiply".to_owned(), 0x6A),
            ("NumpadAdd".to_owned(), 0x6B),
            ("NumpadSubtract".to_owned(), 0x6D),
            ("NumpadDecimal".to_owned(), 0x6E),
            ("NumpadDivide".to_owned(), 0x6F),
        ]);

        let width = unsafe { GetSystemMetrics(SM_CXSCREEN) }.max(1);
        let height = unsafe { GetSystemMetrics(SM_CYSCREEN) }.max(1);
        Arc::new(Self {
            monitor: Mutex::new(InputMonitor {
                x: 0,
                y: 0,
                width,
                height,
            }),
            codes,
        })
    }

    pub fn set_monitor(&self, x: i32, y: i32, width: usize, height: usize) {
        if let Ok(mut monitor) = self.monitor.lock() {
            monitor.x = x;
            monitor.y = y;
            monitor.width = width.min(i32::MAX as usize).max(1) as i32;
            monitor.height = height.min(i32::MAX as usize).max(1) as i32;
        }
    }

    pub fn handle_event(&self, event: &Value) {
        let event_type = event
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        match event_type {
            "mouse_move" => self.mouse_move(
                event.get("x").and_then(Value::as_f64).unwrap_or(0.0),
                event.get("y").and_then(Value::as_f64).unwrap_or(0.0),
            ),
            "mouse_down" => {
                self.sync_button_position(event);
                self.mouse_button(event, true);
            }
            "mouse_up" => {
                self.sync_button_position(event);
                self.mouse_button(event, false);
            }
            "mouse_wheel" => self.mouse_wheel(
                event.get("deltaY").and_then(Value::as_f64).unwrap_or(0.0),
                event.get("deltaX").and_then(Value::as_f64).unwrap_or(0.0),
            ),
            "key_down" => self.key_event(event, true),
            "key_up" => self.key_event(event, false),
            "special_combo" => self.combo(
                event
                    .get("combo")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
            ),
            _ => {}
        }
    }

    fn send_mouse(&self, dx: i32, dy: i32, data: u32, flags: u32) {
        let input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx,
                    dy,
                    mouseData: data,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        unsafe {
            SendInput(1, &input, std::mem::size_of::<INPUT>() as i32);
        }
    }

    fn mouse_move(&self, x: f64, y: f64) {
        let x = x.clamp(0.0, 1.0);
        let y = y.clamp(0.0, 1.0);
        let monitor = self
            .monitor
            .lock()
            .map(|monitor| *monitor)
            .unwrap_or(InputMonitor {
                x: 0,
                y: 0,
                width: 1,
                height: 1,
            });
        let virtual_x = unsafe { GetSystemMetrics(SM_XVIRTUALSCREEN) };
        let virtual_y = unsafe { GetSystemMetrics(SM_YVIRTUALSCREEN) };
        let virtual_w = unsafe { GetSystemMetrics(SM_CXVIRTUALSCREEN) }.max(1);
        let virtual_h = unsafe { GetSystemMetrics(SM_CYVIRTUALSCREEN) }.max(1);
        let pixel_x = monitor.x as f64 + x * monitor.width.saturating_sub(1) as f64;
        let pixel_y = monitor.y as f64 + y * monitor.height.saturating_sub(1) as f64;
        let abs_x = (((pixel_x - virtual_x as f64) / (virtual_w.saturating_sub(1).max(1) as f64))
            * 65535.0)
            .round()
            .clamp(0.0, 65535.0) as i32;
        let abs_y = (((pixel_y - virtual_y as f64) / (virtual_h.saturating_sub(1).max(1) as f64))
            * 65535.0)
            .round()
            .clamp(0.0, 65535.0) as i32;
        self.send_mouse(
            abs_x,
            abs_y,
            0,
            MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
        );
    }

    fn sync_button_position(&self, event: &Value) {
        let Some(x) = event.get("x").and_then(Value::as_f64) else {
            return;
        };
        let Some(y) = event.get("y").and_then(Value::as_f64) else {
            return;
        };
        self.mouse_move(x, y);
    }

    fn mouse_button(&self, event: &Value, down: bool) {
        let button = event
            .get("button")
            .and_then(Value::as_str)
            .unwrap_or("left");
        let flags = match (button, down) {
            ("left", true) => MOUSEEVENTF_LEFTDOWN,
            ("left", false) => MOUSEEVENTF_LEFTUP,
            ("right", true) => MOUSEEVENTF_RIGHTDOWN,
            ("right", false) => MOUSEEVENTF_RIGHTUP,
            ("middle", true) => MOUSEEVENTF_MIDDLEDOWN,
            ("middle", false) => MOUSEEVENTF_MIDDLEUP,
            _ => 0,
        };
        if flags != 0 {
            self.send_mouse(0, 0, 0, flags);
        }
    }

    fn mouse_wheel(&self, delta_y: f64, delta_x: f64) {
        if delta_y != 0.0 {
            self.send_mouse(0, 0, (-delta_y * 1.5) as i32 as u32, MOUSEEVENTF_WHEEL);
        }
        if delta_x != 0.0 {
            self.send_mouse(0, 0, (delta_x * 1.5) as i32 as u32, MOUSEEVENTF_HWHEEL);
        }
    }

    fn key_event(&self, event: &Value, down: bool) {
        let code = event
            .get("code")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let key = event.get("key").and_then(Value::as_str).unwrap_or_default();
        let vk = self.codes.get(code).copied().or_else(|| {
            if key.chars().count() == 1 {
                let ch = key.chars().next()? as u16;
                let mapped =
                    unsafe { windows_sys::Win32::UI::Input::KeyboardAndMouse::VkKeyScanW(ch) };
                (mapped >= 0).then_some((mapped as u16) & 0xFF)
            } else {
                None
            }
        });
        let Some(vk) = vk else { return };
        let mut flags = if down { 0 } else { KEYEVENTF_KEYUP };
        if is_extended_key(code, vk) {
            flags |= KEYEVENTF_EXTENDEDKEY;
        }
        let input = INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: vk,
                    wScan: unsafe { MapVirtualKeyW(vk as u32, 0) } as u16,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        unsafe {
            SendInput(1, &input, std::mem::size_of::<INPUT>() as i32);
        }
    }

    fn combo(&self, combo: &str) {
        match combo {
            "win_d" => self.chord(&["MetaLeft", "KeyD"]),
            "task_manager" => self.chord(&["ControlLeft", "ShiftLeft", "Escape"]),
            "alt_tab" => self.chord(&["AltLeft", "Tab"]),
            _ => {}
        }
    }

    fn chord(&self, codes: &[&str]) {
        for code in codes {
            self.key_event(&serde_json::json!({"code": code}), true);
        }
        for code in codes.iter().rev() {
            self.key_event(&serde_json::json!({"code": code}), false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn right_alt_and_numpad_enter_keep_their_extended_identity() {
        let controller = InputController::new();
        assert_eq!(controller.codes.get("AltLeft"), Some(&0xA4));
        assert_eq!(controller.codes.get("AltRight"), Some(&0xA5));
        assert!(is_extended_key("AltRight", 0xA5));
        assert!(!is_extended_key("Enter", 0x0D));
        assert!(is_extended_key("NumpadEnter", 0x0D));
    }
}

#[allow(dead_code)]
fn _screen_size(controller: &InputController) -> (i32, i32) {
    controller
        .monitor
        .lock()
        .map(|monitor| (monitor.width, monitor.height))
        .unwrap_or((1, 1))
}
