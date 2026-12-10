//! Safe, serialized access to libotr. The C adapter is from Irkki (see LICENSE-Irkki).
use crate::{Event, Result};
use std::{
    ffi::{c_char, c_int, CStr, CString},
    path::Path,
    sync::Mutex,
};

static LIBOTR: Mutex<()> = Mutex::new(());
#[repr(C)]
struct Packet {
    kind: c_int,
    peer: *const c_char,
    text: *const c_char,
    next: *const Packet,
}
enum Native {}
extern "C" {
    fn irkki_otr_new(dir: *const c_char, nick: *const c_char) -> *mut Native;
    fn irkki_otr_free(state: *mut Native);
    fn irkki_otr_run(
        state: *mut Native,
        op: *const c_char,
        peer: *const c_char,
        text: *const c_char,
        budget: c_int,
    ) -> c_int;
    fn irkki_otr_packets(state: *mut Native) -> *const Packet;
    fn irkki_otr_clear(state: *mut Native);
}
pub(crate) struct Otr(*mut Native);
// Every native access, including destruction, holds the process-wide libotr lock.
unsafe impl Send for Otr {}
impl Otr {
    pub fn new(dir: &Path, nick: &str) -> Result<Self> {
        let _lock = LIBOTR.lock().map_err(|_| "libotr lock poisoned")?;
        let dir = CString::new(dir.to_str().ok_or("invalid identity directory")?)
            .map_err(|e| e.to_string())?;
        let nick = CString::new(nick).map_err(|e| e.to_string())?;
        let ptr = unsafe { irkki_otr_new(dir.as_ptr(), nick.as_ptr()) };
        if ptr.is_null() {
            Err("Cannot load or create the OTR identity".into())
        } else {
            Ok(Self(ptr))
        }
    }
    pub fn run(&mut self, op: &str, peer: &str, text: &str, budget: usize) -> Result<Vec<Event>> {
        let _lock = LIBOTR.lock().map_err(|_| "libotr lock poisoned")?;
        let [op, peer, text] = [op, peer, text].map(CString::new);
        let (op, peer, text) = (
            op.map_err(|e| e.to_string())?,
            peer.map_err(|e| e.to_string())?,
            text.map_err(|e| e.to_string())?,
        );
        // Packets belong to the native context and are copied before clearing it.
        unsafe {
            let failed = irkki_otr_run(
                self.0,
                op.as_ptr(),
                peer.as_ptr(),
                text.as_ptr(),
                budget as c_int,
            ) != 0;
            let mut out = Vec::new();
            let mut packet = irkki_otr_packets(self.0);
            while !packet.is_null() {
                let p = &*packet;
                let text = CStr::from_ptr(p.text).to_string_lossy().into_owned();
                out.push(match p.kind {
                    1 => Event::Wire {
                        peer: CStr::from_ptr(p.peer).to_string_lossy().into_owned(),
                        text,
                    },
                    2 => Event::Plain {
                        text,
                        encrypted: true,
                    },
                    _ => Event::Notice(text),
                });
                packet = p.next;
            }
            irkki_otr_clear(self.0);
            if failed {
                return Err(out
                    .iter()
                    .filter_map(|e| {
                        if let Event::Notice(t) = e {
                            Some(t.as_str())
                        } else {
                            None
                        }
                    })
                    .collect::<Vec<_>>()
                    .join("; "));
            }
            Ok(out)
        }
    }
}
impl Drop for Otr {
    fn drop(&mut self) {
        let _lock = LIBOTR.lock().unwrap_or_else(|e| e.into_inner());
        unsafe {
            irkki_otr_free(self.0);
        }
    }
}
