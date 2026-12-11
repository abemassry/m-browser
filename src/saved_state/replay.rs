//! Saving a component by its inputs: record the events a wasi-gfx
//! component receives, and resume it by running it afresh and giving it
//! the same events again.
//!
//! wasmtime 41 cannot save a running component's stack, GPU objects or
//! resource handles (docs/15-saved-states.md, Limits). But a program that
//! reads no clock and no random numbers is deterministic: given the same
//! inputs in the same order, it reaches the same state. For such a
//! component the inputs are its whole state. triangle.wasm is one: a click
//! turns it from red to green and back.
//!
//! ```text
//! running:   window events -> surface proxy -> component
//!                         \-> recorded (Input)
//! quitting:  module id + recorded inputs -> <module>-<UTC>-<n>-<tab>.wasmsavestate
//! resuming:  the component starts afresh; each recorded input is sent once
//!            the component listens, and the next only after it took the last
//! ```
//!
//! Pointer moves are recorded coalesced (only the last of a run of moves):
//! the runtime drops moves while its queue is full anyway, so a component
//! cannot depend on seeing every one. Key presses are not recorded yet
//! (winit's key codes cannot be written to a file without a crate feature
//! m-browser does not enable): a component that received one is not saved.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use super::{Engine, Header, Launch, Mode, ModuleId, StateReader, StateWriter, TAG_INPUT};

/// An input event a component received, in window pixels.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
pub enum Input {
    PointerDown { x: f64, y: f64 },
    PointerUp { x: f64, y: f64 },
    PointerMove { x: f64, y: f64 },
}

/// Add an input to a log, coalescing runs of pointer moves.
pub fn record(log: &mut Vec<Input>, input: Input) {
    if let (Input::PointerMove { .. }, Some(Input::PointerMove { .. })) = (input, log.last()) {
        *log.last_mut().unwrap() = input;
    } else {
        log.push(input);
    }
}

/// Whether a component can be saved by its inputs: `Err` says why not.
/// It must read no clock and no random numbers, through which its state
/// could depend on more than its inputs.
pub fn deterministic(path: &Path) -> Result<(), String> {
    use wasmparser::{Parser, Payload};
    let wasm = std::fs::read(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    for payload in Parser::new(0).parse_all(&wasm) {
        let payload = payload.map_err(|e| format!("{} is not a component: {e}", path.display()))?;
        if let Payload::ComponentImportSection(imports) = payload {
            for import in imports {
                let name = import.map_err(|e| e.to_string())?.name.0;
                if name.starts_with("wasi:clocks/") || name.starts_with("wasi:random/") {
                    return Err(format!("it imports {name}, so its state depends on more than its inputs"));
                }
            }
        }
    }
    Ok(())
}

/// A component's saved inputs.
#[derive(Debug)]
pub struct Replay {
    pub module: PathBuf,
    /// Saves of this owner's component so far.
    pub counter: u32,
    pub inputs: Vec<Input>,
}

/// Write `inputs` for the component at `module` into a new saved state in
/// `dir`.
pub fn save(module: &Path, owner: &str, counter: u32, inputs: &[Input], dir: &Path) -> Result<PathBuf> {
    let (id, _) = ModuleId::of_file(module)?;
    let created = super::unix_now();
    let header = Header {
        engine: Engine::InputReplay,
        mode: Mode::Hibernate,
        module: id,
        launch: Launch::Component,
        m_browser_version: env!("CARGO_PKG_VERSION").to_string(),
        created_unix_secs: created,
        owner: owner.to_string(),
        counter,
    };
    let path = dir.join(super::file_name(module, created, counter, owner));
    let mut writer = StateWriter::create(&path, &header)?;
    writer.section(TAG_INPUT, &postcard::to_allocvec(inputs)?)?;
    writer.finish()
}

/// Read a component's saved inputs; refused if its module changed.
pub fn load(path: &Path) -> Result<Replay> {
    let mut reader = StateReader::open(path)?;
    let header = reader.header.clone();
    if header.engine != Engine::InputReplay {
        bail!("{} is not a component's saved inputs", path.display());
    }
    let mut inputs = None;
    while let Some(mut section) = reader.next()? {
        if section.tag == TAG_INPUT {
            inputs = Some(postcard::from_bytes::<Vec<Input>>(&section.read_rest()?)?);
        }
        section.end()?;
    }
    let (now, _) = ModuleId::of_file(Path::new(&header.module.path))
        .with_context(|| format!("cannot read {}, the component the state was saved from", header.module.path))?;
    if now.sha256 != header.module.sha256 {
        bail!("{} has changed since the state was saved; it resumes only with the same component", now.path);
    }
    Ok(Replay {
        module: PathBuf::from(&header.module.path),
        counter: header.counter,
        inputs: inputs.with_context(|| format!("{} has no inputs section", path.display()))?,
    })
}

/// The state of one of a surface's event channels, read from the surface
/// proxy's debug text (`format!("{proxy:?}")`): how many receivers listen,
/// and whether its queue is empty. The runtime's listener takes an event
/// from the queue only when the component polls for it, so an empty queue
/// means the component took what was sent. (wasi-surface-wasmtime keeps its
/// channels private; their `Debug` output is the only window on them.)
/// `None` while the channel's lock is held, or if the text is not as
/// expected.
pub fn channel_state(proxy_debug: &str, channel: &str) -> Option<(usize, bool)> {
    let start = proxy_debug.find(&format!("{channel}: Sender"))?;
    let rest = &proxy_debug[start..];
    // This channel's part ends where the next field starts.
    let end = rest[channel.len()..].find("_sender: Sender").map_or(rest.len(), |i| i + channel.len());
    let part = &rest[..end];
    let queue = part.find("queue: ")?;
    let empty = part[queue + "queue: ".len()..].starts_with("[]");
    let count = part.find("receiver_count: ")?;
    let digits: String =
        part[count + "receiver_count: ".len()..].chars().take_while(|c| c.is_ascii_digit()).collect();
    Some((digits.parse().ok()?, empty))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::saved_state::tests::TestDir;

    #[test]
    fn moves_are_coalesced() {
        let mut log = Vec::new();
        record(&mut log, Input::PointerMove { x: 1.0, y: 1.0 });
        record(&mut log, Input::PointerMove { x: 2.0, y: 2.0 });
        record(&mut log, Input::PointerDown { x: 2.0, y: 2.0 });
        record(&mut log, Input::PointerUp { x: 2.0, y: 2.0 });
        record(&mut log, Input::PointerMove { x: 3.0, y: 3.0 });
        assert_eq!(
            log,
            [
                Input::PointerMove { x: 2.0, y: 2.0 },
                Input::PointerDown { x: 2.0, y: 2.0 },
                Input::PointerUp { x: 2.0, y: 2.0 },
                Input::PointerMove { x: 3.0, y: 3.0 },
            ]
        );
    }

    #[test]
    fn inputs_round_trip_and_changed_modules_are_refused() {
        let dir = TestDir::new("replay");
        let module = dir.0.join("triangle.wasm");
        std::fs::write(&module, wat::parse_str("(component)").unwrap()).unwrap();
        assert_eq!(deterministic(&module), Ok(()));
        let inputs = [Input::PointerDown { x: 10.0, y: 20.0 }, Input::PointerUp { x: 10.0, y: 20.0 }];
        let path = save(&module, "0123456789ab", 1, &inputs, &dir.0).unwrap();
        assert!(path.to_string_lossy().ends_with("-1-0123456789ab.wasmsavestate"), "{}", path.display());
        let replay = load(&path).unwrap();
        assert_eq!((replay.inputs.as_slice(), replay.counter), (&inputs[..], 1));
        std::fs::write(&module, wat::parse_str("(component (core module))").unwrap()).unwrap();
        assert!(format!("{:#}", load(&path).unwrap_err()).contains("has changed"));

        let clocked = dir.0.join("clocked.wasm");
        std::fs::write(
            &clocked,
            wat::parse_str(r#"(component (import "wasi:clocks/monotonic-clock@0.2.0" (instance)))"#).unwrap(),
        )
        .unwrap();
        assert!(deterministic(&clocked).unwrap_err().contains("wasi:clocks/monotonic-clock"));
    }

    /// A display with no window behind it, enough to build a surface.
    struct NoWindow;
    impl raw_window_handle::HasDisplayHandle for NoWindow {
        fn display_handle(&self) -> Result<raw_window_handle::DisplayHandle<'_>, raw_window_handle::HandleError> {
            Err(raw_window_handle::HandleError::Unavailable)
        }
    }
    impl raw_window_handle::HasWindowHandle for NoWindow {
        fn window_handle(&self) -> Result<raw_window_handle::WindowHandle<'_>, raw_window_handle::HandleError> {
            Err(raw_window_handle::HandleError::Unavailable)
        }
    }
    impl wasi_graphics_context_wasmtime::DisplayApi for NoWindow {
        fn height(&self) -> u32 {
            1
        }
        fn width(&self) -> u32 {
            1
        }
        fn request_set_size(&self, _: Option<u32>, _: Option<u32>) {}
    }

    #[test]
    fn channel_states_are_read_from_a_real_proxy() {
        let surface = wasi_surface_wasmtime::Surface::new(Box::new(NoWindow));
        let text = format!("{:?}", surface.proxy());
        assert_eq!(channel_state(&text, "pointer_down_sender"), Some((0, true)), "{text}");
        assert_eq!(channel_state(&text, "frame_sender"), Some((0, true)), "{text}");
        let busy = "pointer_down_sender: Sender { inner: Mutex { data: Inner { queue: [(PointerEvent { x: 1.0, y: 2.0 }, 1)], \
                    capacity: 5, receiver_count: 1, inactive_receiver_count: 1 } } }, pointer_move_sender: Sender { inner: \
                    Mutex { data: Inner { queue: [], capacity: 5, receiver_count: 2 } } }";
        assert_eq!(channel_state(busy, "pointer_down_sender"), Some((1, false)));
        assert_eq!(channel_state(busy, "pointer_move_sender"), Some((2, true)));
        assert_eq!(channel_state("pointer_down_sender: Sender { inner: Mutex { data: <locked> } }", "pointer_down_sender"), None);
    }
}
