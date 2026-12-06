//! Text an agent asks to copy (OSC 52), written to the Windows clipboard away from the window's
//! thread. Agents like Antigravity send the request again and again while a selection is dragged,
//! and the clipboard can be held by another program meanwhile: written on the window's thread, each
//! request waited on the clipboard and the app stopped taking input, and the constant rewriting kept
//! other programs from pasting. One worker takes the latest text after a short pause, skips text it
//! has just written, and gives up quietly if the clipboard stays busy.

use std::sync::LazyLock;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

static WORKER: LazyLock<Sender<String>> = LazyLock::new(|| {
    let (tx, rx) = channel();
    std::thread::Builder::new().name("crew-clipboard".into()).spawn(move || run(rx)).ok();
    tx
});

/// Puts text on the clipboard soon, in the background; a newer request replaces an older one.
pub fn set_text(text: String) {
    let _ = WORKER.send(text);
}

fn run(rx: Receiver<String>) {
    let mut last = String::new();
    while let Ok(mut text) = rx.recv() {
        // A burst of requests (a selection being dragged) becomes one write: the last of them.
        std::thread::sleep(Duration::from_millis(120));
        while let Ok(newer) = rx.try_recv() {
            text = newer;
        }
        if text == last {
            continue;
        }
        if write(&text) {
            last = text;
        }
    }
}

fn write(text: &str) -> bool {
    use windows::Win32::Foundation::{GlobalFree, HANDLE};
    use windows::Win32::System::DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData};
    use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
    const CF_UNICODETEXT: u32 = 13;
    let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    // Another program may have the clipboard open: try for about half a second.
    for _ in 0..25 {
        unsafe {
            if OpenClipboard(None).is_err() {
                std::thread::sleep(Duration::from_millis(20));
                continue;
            }
            let mut ok = false;
            if EmptyClipboard().is_ok() {
                if let Ok(hmem) = GlobalAlloc(GMEM_MOVEABLE, wide.len() * 2) {
                    let ptr = GlobalLock(hmem) as *mut u16;
                    if ptr.is_null() {
                        let _ = GlobalFree(Some(hmem));
                    } else {
                        std::ptr::copy_nonoverlapping(wide.as_ptr(), ptr, wide.len());
                        let _ = GlobalUnlock(hmem);
                        ok = SetClipboardData(CF_UNICODETEXT, Some(HANDLE(hmem.0))).is_ok();
                        if !ok {
                            let _ = GlobalFree(Some(hmem));
                        }
                    }
                }
            }
            let _ = CloseClipboard();
            return ok;
        }
    }
    false
}
