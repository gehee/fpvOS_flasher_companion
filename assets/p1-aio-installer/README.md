# The P1 AIO's installer

The stock side of the BETAFPV P1 AIO install, which `src/aio_bundle.rs` packs
with the firmware from the flasher's catalog (the AIO's `.fwu`) into
`fpvos-p1-aio-install.tar`, the bundle the fpvOS build makes. None of it is
firmware:

- `install.sh`: runs on stock 2.1.2 over SSH: `check`, `bank1`, `select`.
- `gpt-tail.bin`: the boot record that selects bank 1 (the reference unit's
  GPT record 0 with the bank moved, generation 2), from `mkgptbank.py`.
- `stock-2.1.2-gpt-primary.bin`: that reference unit's record 0. Each unit's
  is the same but for its GUIDs and CRCs: before each step the app reads the
  unit's own and makes its `gpt-tail.bin` from it (`src/aio_gpt.rs`), and the
  bundle carries that record's SHA-256 (`gpt0.sha256`) for `install.sh`.
- `stock-2.1.2-gpt-backup-bank1.bin` and `gpt-head.bin`: the same pair for a
  unit whose stock runs from bank 1: the flash's last 0x5000 bytes of such a
  unit (its record 1), and the gpt partition's first 0x5000 bytes that select
  bank 0 there (`mkgptbank.py --from-backup`). The app makes each such unit's
  `gpt-head.bin` from its own record 1, and the bundle then carries
  `gpt1.sha256` (fpvOS `board/p1-aio/README.md`, "A unit whose stock runs
  from bank 1").
- `tests/`: a second unit's record 0 (from its installer log, also as `od`
  printed it) and `mkgptbank.py`'s tail for it, for the tests.
- `proc-mtd.expected`: stock 2.1.2's `/proc/mtd`, which the installer checks.
- `README.txt`: the bundle's README, for whoever unpacks it by hand.

From fpvOS `br-external/board/p1-aio/` (branch `next`, 9896b5a), as its
build packs them (`output/p1-aio/images/fpvos-p1-aio-install/`). A bundle this
app makes from that build's `.fwu` is byte for byte the build's own
(`aio_bundle::tests::the_bundle_is_the_builds_own`). Take them from a new
build when the installer changes.
