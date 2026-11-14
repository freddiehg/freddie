# Apply `to` size on an identity placement

`set_frame` writes size only when `writes_for` returns a shrink or a grow. When `from` and `to` have the same size, both are `None`, and only the origin is written.

figaro’s maximize after a stale stored frame hits that case: `from` and `to` are both the current `visible`. The window on screen is smaller. The size write does not run.

figaro `refactors/pending/placement-frames.md` change 2 deletes the model’s `Known(to)` write. After that, a quarter then maximize before `ReadFrame` is the same identity (`from` still the pre-quarter full rect, `to` the same `visible`). This change has to land first.

## Why shrink / move / grow stays

AX position and size are separate writes. An app validates each against the other. Shrink first, then move, then grow. A size write after a shrink of the same size resets the position. Do not add that write.

## 1. Write `to`’s size when there was no shrink

```rust
// from crates/freddie_windows/src/lib.rs
fn set_frame(window: AXUIElementRef, from: Frame, to: Frame) {
    let Writes { shrink, grow } = writes_for(from, to);
    if let Some(extent) = shrink {
        set_attribute::<Size>(window, CGSize::new(extent.width, extent.height));
    }
    set_attribute::<Position>(window, CGPoint::new(to.x, to.y));
    if let Some(extent) = grow {
        set_attribute::<Size>(window, CGSize::new(extent.width, extent.height));
    } else if shrink.is_none() {
        set_attribute::<Size>(window, CGSize::new(to.width, to.height));
    }
}
```

`grow` already writes `to`’s size. The new branch is only `shrink == None && grow == None`.

```rust
// from crates/freddie_windows/src/lib.rs
    #[test]
    fn an_identity_placement_still_names_the_target_size() {
        let from = Frame {
            x: 0.0,
            y: 25.0,
            width: 1600.0,
            height: 900.0,
        };
        let writes = writes_for(from, from);
        assert_eq!(writes.shrink, None);
        assert_eq!(writes.grow, None);
    }
```

`set_frame` itself is not unit-tested (it talks to AX). The branch is the `else if shrink.is_none()` after `grow`.

Shippable: `SetFrame` with equal sizes still sets AX size to `to` after the move. A quarter (shrink) still does not set size a second time.
