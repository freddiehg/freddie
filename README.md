# freddie

**freddie is a set of tools for building a bespoke control plane for your computer**.

A freddie program ingests a stream of events and produces a stream of effects. One such event is generated when you press a key on your keyboard, and one such effect is a simulated keypress! **So, freddie can be used to build a key remapper.** But the events and effects are arbitrary, and so freddie can be used to build something much more powerful.

Want to ensure that when you connect a specific microphone, Wispr Flow uses that one? Want to rearrange your windows when connecting to a specific monitor? Want a keybinding (accessible from anywhere) to mute/unmute yourself in Google meets/Zoom? Want a hotkey to send a transcribed message to a specific Claude instance? Want to be able to clone a repository, directly from github.com?

All of this is possible with freddie.

Example events include: this key was pressed, this app was foregrounded, this browser tab became active, this external device connected. Example effects include: emit this key, foreground this app, resize this window, run this arbitrary code. A program built on freddie is the central place where the decision of how to respond to an event is made.

And freddie aims to do this in a way that provides a great developer experience.

This repository contains one such demo program, `mercury`, and you should not expect it to fit your use case. It is here to be read, run, studied, used as an example, forked, and modified. See below for more information.

## `mercury`

This repository contains a sample program built with freddie, entitled `mercury`. It is MacOS-only, and requires accessibility permissions. At most, one instance of `mercury` runs at a time.

You should not expect it to fit your use case. It is here to be read, run, studied, used as an example, forked, and modified.

### Running `mercury`

`mercury` is the example program, built with freddie, and is included in this repository.

To install it, clone the repository. From the root, `cargo run -p mercury` or `cargo install --path crates/mercury && mercury`.

That builds mercury and starts it as a detached daemon, then exits. You can run the following:

```
# these start mercury in the background
mercury
mercury start

mercury restart
mercury stop
mercury status
mercury logs

# start mercury at login, and stop doing so
mercury install
mercury uninstall
```

### `mercury` user guide

I would recommend you, in addition to starting `mercury`, run `mercury logs`. This will allow you to see the state after every event. As of the commit of this writing, it boots up into this state:

```
Mercury { foreground: Foreground { app: Ghostty, navigating: false }, windows: Windows, held: HeldModifiers {}, overlay: None, layer: Typing(TypingLayer { jk: KeySequence {} }) }
```

If you read that state closely, you'll see it booted up into the typing layer. You can also see this by examining the menu bar item, which should show a mercury icon and the string "Typing".

In this **typing** layer, all keystrokes are passed through. The only way to leave the typing layer is to enter the sequence `jk`, which navigates to the home layer. (If you pause for at least 200ms after typing `j`, you will be able to type the characters `jk`.)

From any layer except the typing layer, you can press `o` to show an overlay. If you now press it from the home layer, you'll find that you can press `n` for nav, `t` for typing, `i` for inapp, `s` for site, `r` for resize and `q` for quit.

From the **nav** layer, you can hit `t` for typing, `z` to foreground zed, `f` to foreground finder, `g` to foreground ghostty, `c` to foreground Google Chrome, `space` to open spotlight, and `esc` to go home (all non-typing layers send you home after you type `esc`). (These aren't the apps you use?? Fork it!)

When an app is foregrounded, if you enter the **inapp** layer (`i` from home), you'll have keybindings that are custom to that app. In Chrome, `r` refreshes, and `l` selects the location bar, `shift-l` copies the location, `cmd-l` copies just the host (i.e. `www.x.com` from `https://www.x.com/foo`). (This has other behavior for other foregrounded apps, see the source code.)

There is also a Chrome extension (at ./chrome-extension) that you can load into Chrome, which will report the URL of the foregrounded tab. If you do this, then the **site** layer (accessible via `s` from home or from inapp) will have per-site bindings. For example, on `claude.ai`, `n` will create a new chat (normally bound to `cmd-shift-o`) and leave you in the typing layer, since a new chat lands in its prompt box.

In the **resize** layer (`r` from home), `up` maximizes a window, `right` resizes to the right half, `left` resizes to the left half.

And in addition, mercury creates a menu bar item, which shows the current layer name and exposes a "quit" option. If you, while iterating, end up with a non-responsive keyboard, you can still save yourself :)

## Architecture of `mercury`, a freddie program

### Big picture

Every freddie app, including `mercury`, will have a similar model, which should be familiar to those acquainted with the [elm architecture](https://guide.elm-lang.org/architecture/). A program maintains some state and receives a stream of events. These events are dispatched, which may result in a handler getting called. Which specific handler is executed depends on the program state. A handler can mutate the state and return effects. These effects are handled.

The "regular program" part is the setup: subscribe to streams of events and turn those into an enum, and call `let effects = state.handle(event).unwrap_or_default()`, and then for each effect, handle it.

The "freddie" part of the program is everything that happens when you call `state.handle(event)`. Conveniently, `handle` is a pure state transformer: you pass the state and event in, and you receive the updated state and effects out. This makes it extremely easy to test!

> To be pedantic: `state.handle` can also create timer effects (which bump a global ID), and dropping the corresponding timer guard prevents those timer effects from firing. But because we don't execute effects in tests, including timer effects, `state.handle` remains pure and testable. Likewise, we don't assert anything about timer IDs.

With that out of the way, let's discuss the specifics of `mercury`.

### `mercury` setup

`mercury` uses `clap` to parse commands. The main subcommand is `mercury start`, which calls a hidden internal command, `mercury daemon`, which does the following:

- Takes the single-instance lock, so multiple instances of `mercury` cannot run at the same time.
- Creates the initial state.
- Puts up the menu bar item.
- Grabs the keyboard, which swallows every key and hands it to the model as an event. The grab also hands back an emitter, which is how keys get back out.
- Subscribes to the other sources: the frontmost app, the event socket on `127.0.0.1:3883`, and SIGTERM.
- For each event, calls `state.handle(event)`, which gives us a vector of effects.
- For each effect, handles it. For example, doing so might emit a keypress, foreground an app, change the menu bar text, or quit mercury.

### `mercury` data model

The `mercury` data model is what controls which handler is executed when you call `state.handle(event)`. `mercury` intentionally has a fairly standard data model, designed to be easily extended and modified for your use case.

In the simplest case, the state is a nested enum. For example, `struct Mercury` contains a `#[resolve_into] layer: Layer` field, which is an enum. Different keys can be bound on different layers. For example, `c` navigates to Google Chrome iff `matches!(state.layer, Layer::Nav(_))`, but not in other layers.

Here, the handlers bound on `NavLayer` take precedence over the handlers bound on `Layer`, which take precedence over the handlers bound on `Mercury`. (Ideally, we would like to error if an event would be handled twice. That is not currently enabled in freddie.)

However, this runs into a limitation! How do you handle the currently foregrounded app, which is only relevant in the inapp layer? On the other hand, `struct AppLayer` could have `#[resolve_into] currently_foregrounded_app: CurrentlyForegroundedApp`, and that would work! But, that means that when you navigate to the inapp layer, you must know (or discover) the foregrounded app.

Discovering it at that time is not a great pattern. Learning what app is foregrounded is quick, so in this specific case, it wouldn't be a problem. But, what if it wasn't so easy? For example, if finding out meant making a network request? Regardless, doing so is impure, and thus violates one of the basic tenets of freddie: `state.handle` is pure.

So, we must know what app is foregrounded. Hence, the root `Mercury` struct keeps track of what app is foregrounded. But now, how to populate `#[resolve_into] currently_foregrounded_app`? Do we copy the state when transitioning? That works, but it also means that we have to be careful and not only maintain the state at the root, but also keep the state wherever it is used up-to-date.

The solution that freddie offers is virtual fields.

A virtual field is a child level that is computed during dispatch instead of stored in the state. `AppLayer` declares one with `#[derived_child(app_data)]`. `app_data` is a function that returns a struct that implements `Bind`:

```rust
/// Reads the foregrounded app, the only copy, and builds the level for it.
const fn app_data(path: &AppLayerPath) -> Option<AppData> {
    // AppLayer -> Layer -> Mercury.
    let root = path.parent().parent();
    match &root.foreground {
        Foregrounded::Chrome => Some(AppData::Chrome(ChromeApp::new())),
        Foregrounded::Ghostty => Some(AppData::Ghostty(GhosttyApp::new())),
        _ => None
    }
}
```

When dispatch reaches `AppLayer`, it calls `app_data`, which walks up to the root, reads the one copy of the frontmost app, and hands back the level to descend into. So we bind `r` to refresh only while Chrome is frontmost.

And when we receive the next event, we re-call `app_data`, so we never have to worry about stale bindings.

### Bindings

A binding is a trigger and the handler it runs, written on the level where it applies. Say we want a volume layer, where `up` and `down` change the volume and the layer remembers what it set it to. `mercury` does not ship this one, but it is small enough to write out in full.

The volume lives on the layer, because that is the only place it is used:

```rust
#[derive(Bind, Debug)]
#[node(parent = LayerPath)]
#[binds(MercuryStruct)]
#[bind(
    Key::UpArrow.down() => louder,
    Key::DownArrow.down() => quieter,
)]
pub struct VolumeLayer {
    volume: u8,
}
```

And the handler:

```rust
fn louder<'a>(_ev: &KeyEvent, node: Node<VolumeLayerPath<'a>, ()>) -> MercuryEffect {
    let layer: &mut VolumeLayer = node.parent.get_mut();
    layer.volume = layer.volume + 10;
    MercuryEffect::SetVolume(layer.volume)
}
```

`node.parent` is the path to the level the binding was written on, so `get_mut` hands back this layer, unconditionally. There is no question of whether the volume layer is the active one. `louder` runs because it was, and the path is what says so.

`louder` asks for one thing, so it returns one thing. `Bindings::Output` is what *dispatch* returns and is still `Vec<MercuryEffect>`; a handler returns anything that is `Into` that, and dispatch converts. A handler with several effects to ask for returns the vector as before:

```rust
/// One effect, returned bare.
pub(crate) const fn refresh<E, N>(_ev: &E, _node: N) -> MercuryEffect {
    tap(Key::KeyR, ModifierFlags::COMMAND)
}

/// Several, returned as the vector.
pub(crate) fn replay(presses: Vec<KeyPress>) -> Vec<MercuryEffect> {
    // ...
}
```

The conversion that makes the first one compile belongs to `mercury`, not to the framework:

```rust
impl From<MercuryEffect> for Vec<MercuryEffect> {
    fn from(effect: MercuryEffect) -> Self {
        vec![effect]
    }
}
```

So what a handler may return is the program's decision. Write the `From` impl for `Option<MercuryEffect>`, or for `()` to cover the handlers that only mutate state, and handlers may return those too.

That is the point of the typed path. Written against the whole state instead, the handler has to recover what dispatch already knew:

```rust
fn louder(state: &mut Mercury) -> Vec<MercuryEffect> {
    let Layer::Volume(layer) = &mut state.layer else {
        unreachable!("bound in the volume layer")
    };
    // ...
}
```

That `unreachable!` has nothing to guard, and the compiler cannot tell. A state a binding cannot be reached in is not an arm that panics, it is a value the handler is never handed.

A handler that needs more than its own level climbs. `node.parent.into_parent()` is the `Layer` above, and one more is the root, `&mut Mercury`, which is how `esc` sets the layer back to home from wherever it was pressed.

### Triggers

A trigger is the other half of a binding, and it answers one question: does this event run this handler? Two things have to line up. The event has to be of the kind the trigger reads, and the trigger has to match what that event carries.

A freddie program has one event type, whose variants are its sources:

```rust
pub enum MercuryEvent {
    Key(KeyEvent),
    Foreground(ForegroundEvent),
    Tab(TabEvent),
    Quit(Quit),
    Timer(TimerFired),
}
```

A trigger names the variant it reads and says what matching means:

```rust
pub trait EventTrigger {
    type Event;
    fn is_matching(&self, event: &Self::Event) -> bool;
}
```

Dispatch narrows the event to `&Self::Event` first, with a `TryFrom`, and asks `is_matching` only if that succeeded. So a key binding never sees a tab event: the narrowing fails, the binding is skipped, and the trigger never runs. Adding a source is adding a variant and the triggers that read it, and nothing that binds a key has to hear about it.

Keys come with several triggers, which differ in how much of the event they look at. `Key::KeyR` matches that key on either press with any modifiers held; `Key::KeyR.down()` is a `KeyPress`, and matches the direction too; `Key::KeyL.down().with(ModifierFlags::COMMAND)` is a `KeyChord`, and matches the modifiers exactly, which is why Chrome binds `l`, `shift-l` and `cmd-l` as three chords rather than one key. `AnyKey` matches every key event there is, and lives at the root as the last resort for whatever no layer claimed.

A trigger does not have to be a constant. It can be a closure over the state its node is bound on:

```rust
#[bind(
    |path| path.get().home_timeout.trigger() => to_home,
)]
```

Every timer fires the same `MercuryEvent::Timer`, so the event alone cannot say which one went off. The layer holds the guard for the timer it set, and that guard's `trigger()` matches its own firing and nothing else. Which node is still holding the guard is what tells two timers apart. The closure is handed a shared reference, so a trigger reads state and cannot write it.

## `mercury logs`

`mercury` appends records through `debug` to `~/Library/Logs/mercury/mercury.log` across runs. Each dispatch record contains the event, its effects and the resulting state.

`FREDDIE_LOG_MAX_BYTES` sets the size limit per log in bytes. A decimal integer from `1` through `18446744073709551615` is valid. An unset or invalid value uses the default of 10,000,000 bytes. For example, `FREDDIE_LOG_MAX_BYTES=20000000 mercury restart` sets a 20 MB limit. While the daemon runs, all clients use its limit. Without a running daemon, each command uses its own environment.

When the next record would exceed the limit, the writer retains the most recent complete records that fit alongside it, up to half the limit. The writer skips individual records larger than the limit. `mercury logs` continues following the file as older records expire.

```sh
mercury logs                 # records at info and above
mercury logs --level debug   # widen that
```

Every record carries the pid of the process that wrote it, because a client verb and the daemon both append to the one file.

## The crates

- `bind`, `bind_macro`, `derive_support`: bindings from a trigger to a handler, and the derives that build them.
- `laserbeam`: the typed mutable path the bindings are built over.
- freddie: the framework itself, over the two above.
- `freddie_keys`: keys, presses, and modifier flags.
- `freddie_keyboard`: grabbing the keyboard and emitting keys.
- `freddie_app_nav`: foregrounding an app, and watching which one is frontmost.
- `freddie_windows`: placing the focused window.
- `freddie_menu_bar`, `freddie_overlay`, `freddie_main_loop`: the menu-bar item, the keymap overlay, and the run loop they need.
- `freddie_event_socket`: the loopback WebSocket external events arrive on.
- `freddie_single_instance`: the lock that keeps one mercury running.
- `mercury`: the application.

## Roadmap

Work is haphazardly planned in `refactors/pending/` and moved to `refactors/past/` once it has shipped.

## Alternatives

### Why freddie? Why not karabiner? Why not hammerspoon?

In many ways freddie is a replacement for Karabiner and other keyboard remappers. These are excellent programs, but they are limited in their customizability due to being configuration-driven. For example, you can bind keys differently in Karabiner based on which app is foregrounded, but not which Chrome tab is active or which devices are connected. And so, if you want to do that, you have three bad options:

- emit a (hopefully unused) keypress that changes some internal Karabiner state, and make sure to keep that state in sync, or
- bind all keys for all states, and then have the handler know what to do, or
- use an external program, such as hammerspoon.

Most folks will choose the third option, leading to a spaghettification of configuration code, and a difficulty reasoning about the overall state.

### What alternative is there to being configuration-driven?

With Karabiner, you download a binary and provide a configuration. With freddie, you fork the repository, make the changes you want, and run `cargo build` to generate the new binary.

That gives the freedom to do whatever you want: you can respond to whatever events you want, and you can manage state however you choose, and your handlers receive this state.

This comes at a cost. For very simple cases, writing programs is more work than using a configuration file. But freddie aims to provide a great developer experience, and is a better option for certain complicated use cases, and besides: LLMs make writing programs a lot easier than before. So, have an LLM do it :)

### Why not Hammerspoon?

Hammerspoon is a real programming environment, and you can write whatever you want in Lua, including everything freddie does. The difference is in the state model and in the developer experience.

Hammerspoon gives you watchers and callbacks: an `hs.hotkey.modal` here, an `hs.application.watcher` there, an `hs.eventtap` around them, each closing over its own local variables. There is no one value that answers "what is the keyboard doing right now" — the answer is distributed across the closures, and keeping them consistent is your job. freddie has a single state, a single queue, and one dispatch per event, so what a key does is a pure function of that state and that event. That is what makes the keymap unit-testable.

And Hammerspoon requires you to write Lua, which means bringing footguns into the home and calling them pets. Good luck! Hope you're not building software that you're relying on. But if that's your thing, then you'll probably like Hammerspoon!

### Why not X, Y or Z?

There are lots of options! I've been a happy user of many of them (including [Karabiner](https://karabiner-elements.pqrs.org/), [Hammerspoon](https://www.hammerspoon.org/), [BetterTouchTool](https://folivora.ai/), [Homerow](https://www.homerow.app/) and [Vimium](https://vimium.github.io/)). But I didn't find any that provided the flexibility, safety and totality that freddie provides. And I prefer programming to configuration!

In practice, I will incorporate many of these into my freddie program. For example, Homerow is great! I don't (necessarily) want to recreate its functionality, and will probably trigger it from freddie. And I can't live without Vimium.

### So, why did you build this?

There are the immediate reasons:

- It's fun, and provides a sense of satisfaction, to build something that provides values to the world.
- It's an important new skill, and I need practice leveraging LLMs to write more, better software.
- The costs have gone down.

And there's a deeper reason:

- There's a flywheel effect. The way I build software tends to build on itself. The ideas from [Relay](https://relay.dev) informed [Isograph](https://isograph.dev), which informed [Barnum](https://barnum-circus.github.io), which inform freddie. And the ideas in freddie will inform an impending Isograph rewrite.

Ultimately, I see all of these as tackling the same problem from a different angle: how to provide great DevEx for producing complicated apps that are correct and performant by construction?

## Prior art

freddie's event loop follows two existing systems. [Isograph](https://github.com/isographlabs/isograph)'s language server is the same shape: several sources feed one queue, one event is dispatched per iteration, and dispatch is a `ControlFlow` chain that takes the first matching handler. [Barnum](https://github.com/barnum-circus/barnum) goes a step further with deferred effects run off a queue by an async scheduler, whose results feed back as events. freddie's difference from barnum is that its handlers mutate state directly during dispatch, where barnum's only return a value the engine writes back. See `refactors/past/event-loop.md` for detail.

## Contributing

Please reach out! freddie is moving very fast, so my fear is that, in the amount of time it takes to coordinate on the right work, I can just ask my clanker to implement the feature. But I'd love to hear about what you want to see in freddie.

But it should (by and large) be ready for folks to experiment with!
