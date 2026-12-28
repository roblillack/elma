# Development

`cargo test` runs the unit tests and the snapshot tests together.

## Snapshot tests

Every major view — message list, viewer, composer, search, the loading
overlay, the mailbox and account choosers, the save-attachment dialog — is
covered by a snapshot test that drives the real application through synthetic
key events and renders the resulting terminal to SVG. The tests live in
`src/snapshot_tests.rs`, the harness that runs them in `src/test_harness.rs`,
and the frames themselves in `src/snapshots/*.snap.svg` — open one in a browser
to see exactly what the client drew, colors and all.

Each view is snapshotted twice, as `<view>-dark.snap.svg` and
`<view>-light.snap.svg`, in the classic **Tango Dark** and **Tango Light** the
Ubuntu-era GNOME Terminal shipped and most emulators copied. The pair differs
only in the two colors the terminal supplies rather than Elma — Tango Light is
`#2e3436` text on `#eeeeec`, Tango Dark the same two the other way round — and
uses one and the same 16-color Tango palette, which is how the scheme is
defined. Anything Elma colors itself is therefore identical in both frames,
and the pair shows at a glance which of those choices stop working when the
terminal is not the one you happen to use.

Nothing in a frame comes from the machine it was taken on: the mail comes from
a fixture backend rather than the randomised mock one, and the clock the views
read (`src/clock.rs`) is frozen for the duration of a test, so the dates in the
message list and the seconds next to a throbber are the same on every run.

A change to the UI therefore shows up as a changed frame. Review the difference
with

```bash
cargo insta review        # cargo install cargo-insta
```

which shows each changed snapshot and writes back the ones you accept, or set
`INSTA_UPDATE=always` to take the new frames unseen.

## The demo GIF and screenshots

The animation and the screenshots in the [README](../README.md) are recorded through the
same harness, by a script that presses keys: triage a morning's mail and commit the
scheduled actions, open the invoice that is left and save its PDF, then answer the
colleague who asked for a document with that document attached, archive her message and
commit that too. The story is `examples/demo/main.rs`, the mail it works through
`examples/demo/mailbox.rs`, and the camera that rasterises the SVG frames into a GIF
`examples/demo/recorder.rs`. It is recorded in the light colors of Tokyo Night, which is
chosen in `examples/demo/themes.rs`. Along the way the script saves four of its moments,
at twice the GIF's resolution, as the PNGs in `screenshots/`. Re-record both with

```bash
cargo run --release --example demo --features recorder
```

Because it is the real client throughout — real event handling, real rendering,
real backend threads — the recording cannot drift away from what Elma does; a
changed view simply shows up in the next take. Set `ELMA_DEMO_FRAMES=<dir>` to
also dump every frame as a PNG while working on the script.

The pictures of the [themes](themes.md) are taken the same way, and end up in
`docs/themes/`. A new theme has to be added to `examples/demo/themes.rs` for that:

```bash
cargo run --release --example demo --features recorder -- themes
```

## Releases

Changes that users notice are described under `[Unreleased]` in
[`CHANGELOG.md`](../CHANGELOG.md), as part of the pull request.

`cargo release minor --execute` makes a release with
[cargo-release](https://github.com/crate-ci/cargo-release), which turns that
section into the one of the new version. Without `--execute`, the command only
shows what would happen. Once the tag is pushed and the binaries are built, the
section is published as the notes of the GitHub release.
