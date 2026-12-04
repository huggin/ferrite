//! USB HID Boot Keyboard & Mouse class driver -> Linux `evdev` (`/dev/input/eventN`).
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use crate::input::{self, InputDevice, InputId, BUS_USB, BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, EV_KEY, EV_REL, REL_WHEEL, REL_X, REL_Y};
use crate::sync::SpinLock;
use super::xhci::{Xhci, EP_INTR_IN};

/// USB HID Usage Page 0x07 (Keyboard/Keypad) -> Linux `KEY_*` scancode table.
static HID_TO_KEY: [u16; 128] = [
    0,   0,   0,   0,   30,  48,  46,  32,  // 0x00..0x07: -, -, -, -, A, B, C, D
    18,  33,  34,  35,  23,  36,  37,  38,  // 0x08..0x0F: E, F, G, H, I, J, K, L
    50,  49,  24,  25,  16,  19,  31,  20,  // 0x10..0x17: M, N, O, P, Q, R, S, T
    22,  47,  17,  45,  21,  44,  2,   3,   // 0x18..0x1F: U, V, W, X, Y, Z, 1, 2
    4,   5,   6,   7,   8,   9,   10,  11,  // 0x20..0x27: 3, 4, 5, 6, 7, 8, 9, 0
    28,  1,   14,  15,  57,  12,  13,  26,  // 0x28..0x2F: ENTER, ESC, BKSP, TAB, SPACE, -, =, [
    27,  43,  43,  39,  40,  41,  51,  52,  // 0x30..0x37: ], \, #, ;, ', `, ,, .
    53,  58,  59,  60,  61,  62,  63,  64,  // 0x38..0x3F: /, CAPS, F1..F6
    65,  66,  67,  68,  87,  88,  99,  70,  // 0x40..0x47: F7..F12, SYSRQ, SCROLLLOCK
    119, 110, 102, 104, 111, 107, 109, 106, // 0x48..0x4F: PAUSE, INS, HOME, PGUP, DEL, END, PGDN, RIGHT
    105, 108, 103, 69,  98,  55,  74,  78,  // 0x50..0x57: LEFT, DOWN, UP, NUMLOCK, KP/, KP*, KP-, KP+
    96,  79,  80,  81,  75,  76,  77,  71,  // 0x58..0x5F: KPENTER, KP1..KP7
    72,  73,  82,  83,  86,  127, 116, 117, // 0x60..0x67: KP8, KP9, KP0, KP., 102ND, COMPOSE, POWER, KP=
    183, 184, 185, 186, 187, 188, 189, 190, // 0x68..0x6F: F13..F20
    191, 192, 193, 194, 0,   0,   0,   0,   // 0x70..0x77
    0,   0,   0,   0,   0,   0,   0,   0,   // 0x78..0x7F
];

/// HID modifier byte bit -> Linux `KEY_*` (LCtrl, LShift, LAlt, LMeta, RCtrl, RShift, RAlt, RMeta).
static MOD_KEYS: [u16; 8] = [29, 42, 56, 125, 97, 54, 100, 126];

enum HidKind {
    Keyboard { prev: [u8; 8] },
    Mouse { prev_btns: u8 },
}

struct HidInst {
    slot: u8,
    dci: u8,
    dev: Arc<InputDevice>,
    kind: HidKind,
}

static HIDS: SpinLock<Vec<HidInst>> = SpinLock::new(Vec::new());

fn on_hid_report(slot: u8, dci: u8, data: &[u8]) {
    let mut hids = HIDS.lock();
    let Some(h) = hids.iter_mut().find(|x| x.slot == slot && x.dci == dci) else { return };
    match &mut h.kind {
        HidKind::Keyboard { prev } => {
            if data.len() < 8 { return }
            let mut cur = [0u8; 8];
            cur.copy_from_slice(&data[..8]);
            // Rollover error check (0x01 in key slots)
            if cur[2] == 1 && cur[3] == 1 { return }
            let mut changed = false;
            // Modifiers (byte 0)
            let mod_diff = cur[0] ^ prev[0];
            for bit in 0..8 {
                if mod_diff & (1 << bit) != 0 {
                    let pressed = if cur[0] & (1 << bit) != 0 { 1 } else { 0 };
                    h.dev.push(EV_KEY, MOD_KEYS[bit], pressed);
                    changed = true;
                }
            }
            // Key releases (present in prev[2..8], absent in cur[2..8])
            for &old_k in &prev[2..8] {
                if old_k >= 4 && (old_k as usize) < HID_TO_KEY.len() && !cur[2..8].contains(&old_k) {
                    let code = HID_TO_KEY[old_k as usize];
                    if code != 0 { h.dev.push(EV_KEY, code, 0); changed = true; }
                }
            }
            // Key presses (present in cur[2..8], absent in prev[2..8])
            for &new_k in &cur[2..8] {
                if new_k >= 4 && (new_k as usize) < HID_TO_KEY.len() && !prev[2..8].contains(&new_k) {
                    let code = HID_TO_KEY[new_k as usize];
                    if code != 0 { h.dev.push(EV_KEY, code, 1); changed = true; }
                }
            }
            *prev = cur;
            if changed { h.dev.sync(); }
        }
        HidKind::Mouse { prev_btns } => {
            if data.len() < 3 { return }
            let btns = data[0];
            let dx = data[1] as i8 as i32;
            let dy = data[2] as i8 as i32;
            let wheel = if data.len() >= 4 { data[3] as i8 as i32 } else { 0 };
            let mut changed = false;
            let bmap = [(0u8, BTN_LEFT), (1u8, BTN_RIGHT), (2u8, BTN_MIDDLE)];
            for (bit, code) in bmap {
                let was = (*prev_btns >> bit) & 1;
                let now = (btns >> bit) & 1;
                if was != now {
                    h.dev.push(EV_KEY, code, now as i32);
                    changed = true;
                }
            }
            if dx != 0 { h.dev.push(EV_REL, REL_X, dx); changed = true; }
            if dy != 0 { h.dev.push(EV_REL, REL_Y, dy); changed = true; }
            if wheel != 0 { h.dev.push(EV_REL, REL_WHEEL, wheel); changed = true; }
            *prev_btns = btns;
            if changed { h.dev.sync(); }
        }
    }
}

pub fn attach(
    xhci: &Arc<Xhci>,
    slot: u8,
    port: u8,
    speed: u8,
    vid: u16,
    pid: u16,
    name: String,
    iface_num: u8,
    subclass: u8,
    protocol: u8,
    ep_addr: u8,
    max_pkt: u16,
    interval: u8,
) {
    if protocol != 1 && protocol != 2 { return }
    let ep_num = ep_addr & 0x0f;
    let dci = ep_num * 2 + 1; // Interrupt IN

    // If Boot Interface subclass, switch to Boot Protocol (wValue=0) so report layout is guaranteed
    if subclass == 1 {
        let setup_proto = [0x21, 0x0B, 0x00, 0x00, iface_num, 0x00, 0x00, 0x00]; // SET_PROTOCOL(0)
        let _ = xhci.control_xfer(slot, setup_proto, false, &mut []);
    }
    // SET_IDLE(0) so device only sends reports on state change
    let setup_idle = [0x21, 0x0A, 0x00, 0x00, iface_num, 0x00, 0x00, 0x00];
    let _ = xhci.control_xfer(slot, setup_idle, false, &mut []);

    if !xhci.configure_endpoint(slot, dci, EP_INTR_IN, max_pkt.max(8), interval, speed) {
        crate::println!("usb-hid: configure_endpoint failed on slot {} ep {:#x}", slot, ep_addr);
        return;
    }

    let id = InputId { bustype: BUS_USB, vendor: vid, product: pid, version: 0x0111 };
    let phys = format!("usb-xhci-port{}/input{}", port, iface_num);
    let mut idev = input::new_device(name, phys, id);
    let kind = if protocol == 1 {
        idev.ev_bits |= 1u64 << EV_KEY;
        for &k in HID_TO_KEY.iter().chain(MOD_KEYS.iter()) {
            if k != 0 { idev.set_key_bit(k); }
        }
        HidKind::Keyboard { prev: [0; 8] }
    } else {
        idev.ev_bits |= (1u64 << EV_KEY) | (1u64 << EV_REL);
        idev.set_key_bit(BTN_LEFT);
        idev.set_key_bit(BTN_RIGHT);
        idev.set_key_bit(BTN_MIDDLE);
        idev.rel_bits |= (1u64 << REL_X) | (1u64 << REL_Y) | (1u64 << REL_WHEEL);
        HidKind::Mouse { prev_btns: 0 }
    };
    let dev = input::register(idev);
    HIDS.lock().push(HidInst { slot, dci, dev, kind });
    xhci.start_intr_in(slot, dci, max_pkt.min(64).max(8), on_hid_report);
}
