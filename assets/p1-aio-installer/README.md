# The P1 AIO's installer

The stock side of the BETAFPV P1 AIO install, which `src/aio_bundle.rs` packs
with the firmware from the flasher's catalog (the AIO's `.fwu`) into
`fpvos-p1-aio-install.tar`, the bundle the fpvOS build makes. None of it is
firmware:

- `install.sh`: runs on stock 2.1.2 over SSH: `check`, `bank1`, `select`.
- `gpt-tail.bin`: the boot record that selects bank 1 (stock's GPT record 0
  with the bank moved, generation 2), from `mkgptbank.py`.
- `proc-mtd.expected`: stock 2.1.2's `/proc/mtd`, which the installer checks.
- `README.txt`: the bundle's README, for whoever unpacks it by hand.

From fpvOS `br-external/board/p1-aio/` (branch `p1-aio`), as its
build packs them (`output/p1-aio/images/fpvos-p1-aio-install/`). A bundle this
app makes from that build's `.fwu` is byte for byte the build's own
(`aio_bundle::tests::the_bundle_is_the_builds_own`). Take them from a new
build when the installer changes.
