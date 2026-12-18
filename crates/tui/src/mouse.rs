//! Pane-local mouse event encoding for forwarding clicks and scroll to inner PTY applications
//! (only when the child explicitly enabled terminal mouse reporting).

use crossterm::event::{KeyModifiers, MouseButton, MouseEventKind};

/// Encode a pane-local mouse event (0-based `local_col`, `local_row`) into terminal escape bytes
/// for an inner application that requested mouse reporting.
///
/// Uses SGR 1006 (`ESC [ < Cb ; Cx ; Cy M/m`) when `sgr` is true, or legacy X10 encoding otherwise.
pub fn encode_pty_mouse(
    kind: MouseEventKind,
    modifiers: KeyModifiers,
    local_col: u16,
    local_row: u16,
    sgr: bool,
) -> Option<Vec<u8>> {
    let mut mod_bits: u8 = 0;
    if modifiers.contains(KeyModifiers::SHIFT) {
        mod_bits |= 4;
    }
    if modifiers.contains(KeyModifiers::ALT) {
        mod_bits |= 8;
    }
    if modifiers.contains(KeyModifiers::CONTROL) {
        mod_bits |= 16;
    }

    let (base_code, is_release) = match kind {
        MouseEventKind::Down(MouseButton::Left) => (0u8, false),
        MouseEventKind::Down(MouseButton::Middle) => (1u8, false),
        MouseEventKind::Down(MouseButton::Right) => (2u8, false),
        MouseEventKind::Up(MouseButton::Left) => (0u8, true),
        MouseEventKind::Up(MouseButton::Middle) => (1u8, true),
        MouseEventKind::Up(MouseButton::Right) => (2u8, true),
        MouseEventKind::Drag(MouseButton::Left) => (32u8, false),
        MouseEventKind::Drag(MouseButton::Middle) => (33u8, false),
        MouseEventKind::Drag(MouseButton::Right) => (34u8, false),
        MouseEventKind::ScrollUp => (64u8, false),
        MouseEventKind::ScrollDown => (65u8, false),
        _ => return None,
    };

    let cb = base_code | mod_bits;
    let cx = local_col.saturating_add(1);
    let cy = local_row.saturating_add(1);

    if sgr {
        let suffix = if is_release { 'm' } else { 'M' };
        Some(format!("\x1b[<{cb};{cx};{cy}{suffix}").into_bytes())
    } else {
        // Legacy X10 encoding caps coordinates at 223 (223 + 32 = 255) and uses button 3 for release.
        let x10_cb = if is_release { 3 | mod_bits } else { cb };
        let x = cx.min(223) as u8;
        let y = cy.min(223) as u8;
        Some(vec![0x1b, b'[', b'M', x10_cb + 32, x + 32, y + 32])
    }
}
