# Scroll-wheel emit

`Emitter` posts a synthetic scroll-wheel event at the current pointer. macOS routes wheel events to the window under the pointer. figaro's in-app scroll (`figaro/refactors/pending/inapp-scroll.md`) is the first caller; the method is the crate's, not figaro's.

One change.

## 1. `Emitter::scroll`

`core-graphics` `new_scroll_event` is behind the `highsierra` feature. The crate already depends on `0.25` with `link` only.

```toml
// from crates/freddie_keyboard/Cargo.toml
[target.'cfg(target_os = "macos")'.dependencies]
core-graphics = { version = "0.25", features = ["link", "highsierra"] }
```

```rust
// from crates/freddie_keyboard/src/lib.rs
impl fmt::Display for EmitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unmappable(key) => write!(f, "{key:?} has no key code on this OS"),
            Self::Post => f.write_str("could not build or post the event"),
        }
    }
}
```

```rust
// from crates/freddie_keyboard/src/sys/macos.rs
use core_graphics::event::{
    CGEvent, CGEventFlags, CGEventTap, CGEventTapLocation, CGEventTapOptions, CGEventTapPlacement,
    CGEventType, CGKeyCode, CallbackResult, EventField, KeyCode, ScrollEventUnit,
};

impl Emitter {
    /// Post one wheel event: `lines` upward when positive, downward when negative.
    /// Zero is a no-op. Units are wheel lines. The event is stamped with the current
    /// pointer so it lands on the window under the mouse, then posted at the session tap
    /// like [`emit`](Self::emit).
    ///
    /// # Errors
    ///
    /// [`EmitError::Post`] if the OS refused to build or post the event.
    pub fn scroll(&self, lines: i32) -> Result<(), EmitError> {
        if lines == 0 {
            return Ok(());
        }
        autoreleasepool(|_pool| {
            let here = CGEvent::new(self.source.clone()).map_err(|_| EmitError::Post)?;
            let event = CGEvent::new_scroll_event(
                self.source.clone(),
                ScrollEventUnit::LINE,
                1,
                lines,
                0,
                0,
            )
            .map_err(|_| EmitError::Post)?;
            event.set_location(here.location());
            event.post(CGEventTapLocation::Session);
            Ok(())
        })
    }
}
```

Same long-lived `CGEventSource` as key posts. No tag: a wheel event does not re-enter the key tap.

Shippable: `emitter.scroll(5)` scrolls the window under the pointer up five lines; `emitter.scroll(-5)` scrolls it down.
