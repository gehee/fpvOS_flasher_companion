# The install, end to end, against fpvOS's real updater

`run.py` builds fpvOS's `receiver` (the updater that runs in fpvOS recovery) for
the P1 ground units, runs it on a pseudo-terminal behind a relay that stands in
for the unit's USB serial port, serves a firmware catalog over HTTP, and runs the
app's install (`src/install.rs`, built alone by this crate) against it:

- download from the catalog, MD5 and bundle checks;
- update mode, upload, install progress (a stand-in board helper);
- the restart: the port goes away and comes back reporting the installed
  bundle's SHA-256, which the install checks;
- a refusal of update mode, whose reason must reach the user.

Linux only (the receiver is). From this directory:

    cargo build --release
    python3 run.py <fpvOS checkout> target/release/install-e2e <fpvos-p1-gnd-vrx .fwu>
