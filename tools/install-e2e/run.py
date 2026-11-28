#!/usr/bin/env python3
"""The app's install against fpvOS's real updater (receiver.c), over a relayed
pty pair standing in for the unit's USB serial port: clean, send, install,
restart (the port goes away and comes back with the installed bundle's hash).
usage: run.py FPVOS_CHECKOUT CLIENT BUNDLE"""
import hashlib, os, pty, select, signal, socket, subprocess, sys, tempfile, threading, time, tty, json, http.server, functools
from pathlib import Path

fpvos, client, bundle = map(Path, sys.argv[1:4])
PKG = fpvos / 'br-external/package/fpvos-update'
work = Path(tempfile.mkdtemp(prefix='install-e2e-'))
shim = Path(__file__).with_name('shim.c')

# the receiver, built for the P1 ground units, with the test's /etc
subprocess.run([sys.executable, str(PKG / 'generate-profile.py'), str(PKG / 'backends/p1-gnd/profile.json'), str(work / 'profile.c')], check=True)
subprocess.run(['cc', '-O2', '-c', str(shim), '-o', str(work / 'shim.o')], check=True)
(work / 'shim.h').write_text('#include <stdio.h>\nFILE *shim_fopen(const char *, const char *);\n')
subprocess.run(['cc', '-O2', '-Wall', '-Werror', f'-DCLEAN_BOOT_MARKER="{work}/clean-boot"', f'-DUSB_MODE_FILE="{work}/usb-mode"',
                f'-DLOCATION_FILE="{work}/location"', f'-DCLOCK_FILE="{work}/clock"', f'-DRTC_DEVICE="{work}/rtc"', f'-DVERSION_FILE="{work}/fpvos-version"', '-include', str(work / 'shim.h'),
                '-Dfopen=shim_fopen', '-I' + str(PKG / 'src'), str(PKG / 'src/receiver.c'), str(work / 'profile.c'), str(work / 'shim.o'),
                '-o', str(work / 'receiver')], check=True)
(work / 'fpvos-version').write_text('2026.11.beta1\n')

# what the board's helper does, played: clean (or its refusal), install
# (progress in the status file, the hash of what it installed), reboot
helper = work / 'helper'
helper.write_text(f'''#!/bin/sh
echo "$1" >> {work}/calls
case "$1" in
clean) [ -e {work}/refuse-clean ] && {{ echo "GPT 1: no usr_log partition" >&2; echo "P1 preflight failed" >&2; exit 1; }}; exit 0;;
install) d=$(dirname "$2"); printf '40 3 writing kernel\\n' > "$d/status.new" && mv "$d/status.new" "$d/status"; sleep 0.5
  sha256sum "$2" | cut -c1-64 > {work}/installed-next
  printf '100 4 verified direct NAND installation\\n' > "$d/status.new" && mv "$d/status.new" "$d/status"; exit 0;;
reboot) touch {work}/reboot-requested; exit 0;;
*) exit 0;;
esac
''')
helper.chmod(0o700)

# the catalog, as the flasher publishes it
site = work / 'site'
(site / 'firmware/2026.11.beta1/fpvos-p1-gnd/vrx').mkdir(parents=True)
data = bundle.read_bytes()
(site / 'firmware/2026.11.beta1/fpvos-p1-gnd/vrx/fpvos.fwu').write_bytes(data)
(site / 'firmware/catalog.json').write_text(json.dumps({'releases': [{'release': '2026.11.beta1', 'images': [
    {'devices': ['fpvos-p1-gnd'], 'unit': 'vrx', 'unitName': 'P1 HD VRX (Standard or Nano)',
     'file': '2026.11.beta1/fpvos-p1-gnd/vrx/fpvos.fwu', 'name': 'fpvos.fwu', 'size': len(data), 'md5': hashlib.md5(data).hexdigest()}]}]}))
server = http.server.ThreadingHTTPServer(('127.0.0.1', 0), functools.partial(http.server.SimpleHTTPRequestHandler, directory=str(site)))
server.RequestHandlerClass.log_message = lambda *a: None
threading.Thread(target=server.serve_forever, daemon=True).start()
base = f'http://127.0.0.1:{server.server_address[1]}/'

link = work / 'port'

class Unit:
    """The receiver on one pty pair, the client's end on another, relayed."""
    def start(self):
        self.um, us = pty.openpty(); self.cm, cs = pty.openpty()
        for fd in (self.um, us, self.cm, cs): tty.setraw(fd)
        stage = work / 'stage'; stage.mkdir(exist_ok=True, mode=0o700)
        env = dict(os.environ, SHIM_INSTALLED=str(work / 'installed'))
        self.proc = subprocess.Popen([str(work / 'receiver'), os.ttyname(us), str(stage), str(helper)], env=env)
        self.cs_name = os.ttyname(cs)
        self.alive = True
        self.thread = threading.Thread(target=self.relay, daemon=True); self.thread.start()
        time.sleep(0.3)
        if link.is_symlink(): link.unlink()
        link.symlink_to(self.cs_name)
    def relay(self):
        while self.alive:
            r, _, _ = select.select([self.um, self.cm], [], [], 0.1)
            for fd in r:
                try: b = os.read(fd, 65536)
                except OSError: continue
                if b: os.write(self.cm if fd == self.um else self.um, b)
    def unplug(self):
        link.unlink()
        self.alive = False; self.thread.join()
        self.proc.terminate(); self.proc.wait(timeout=5)
        os.close(self.cm); os.close(self.um)

def scenario(name, refuse=False):
    print(f'--- {name}')
    for f in ('calls', 'installed', 'installed-next', 'reboot-requested', 'refuse-clean', 'stage/status', 'clock', 'location'):
        try: (work / f).unlink()
        except FileNotFoundError: pass
    if refuse: (work / 'refuse-clean').touch()
    unit = Unit(); unit.start()
    env = dict(os.environ, FPVOS_INSTALL_PORT=str(link))
    out = []
    p = subprocess.Popen([str(client), 'p1-gnd', 'vrx', base], env=env, stdout=subprocess.PIPE, text=True)
    def watch():
        nonlocal unit
        while p.poll() is None:
            if (work / 'reboot-requested').exists():
                (work / 'reboot-requested').unlink()
                time.sleep(0.5); unit.unplug(); time.sleep(2)
                if (work / 'installed-next').exists(): (work / 'installed-next').rename(work / 'installed')
                unit = Unit(); unit.start()
            time.sleep(0.1)
    w = threading.Thread(target=watch, daemon=True); w.start()
    for line in p.stdout:
        out.append(line.rstrip()); print('   ', line.rstrip()[:200])
    p.wait(); w.join(timeout=5)
    unit.unplug()
    calls = (work / 'calls').read_text().split() if (work / 'calls').exists() else []
    return p.returncode, out, calls

def probe(installed):
    """The app's probe of a unit on fpvOS's USB id: the updater as recovery
    runs it (no installed bundle), or as installed fpvOS runs it."""
    for f in ('installed',):
        try: (work / f).unlink()
        except FileNotFoundError: pass
    if installed: (work / 'installed').write_text(hashlib.sha256(data).hexdigest())
    unit = Unit(); unit.start()
    r = subprocess.run([str(client), 'probe'], env=dict(os.environ, FPVOS_INSTALL_PORT=str(link)), capture_output=True, text=True)
    unit.unplug()
    print(f'--- probe, {"installed" if installed else "installer in memory"}: {r.stdout.strip()}')
    return r.stdout

fails = []
if 'InstallerInMemory { hardware: "P1_GND" }' not in probe(False): fails.append('probe of an installer in memory')
if 'Installed { hardware: "P1_GND", version: "2026.11.beta1" }' not in probe(True): fails.append('probe of installed fpvOS')
sha = hashlib.sha256(data).hexdigest()
rc, out, calls = scenario('install over recovery, restart, check')
if rc != 0 or not any(l.startswith('RESULT OK fpvOS 2026.11.beta1 is installed on your P1 HD VRX') for l in out): fails.append(f'install: rc {rc}')
if calls != ['clean', 'install', 'reboot']: fails.append(f'helper calls {calls}')
if not any(sha in l for l in out): fails.append('restarted unit not checked against the bundle hash')
# then the goggle's zone and clock, as the web flasher gives them (no battery clock here)
if not (work / 'location').exists() or "TZ='" not in (work / 'location').read_text(): fails.append('no time zone given')
if not (work / 'clock').exists() or abs(float((work / 'clock').read_text()) - time.time()) > 120: fails.append('clock not set')
if not any('Its clock is set until it is switched off.' in l for l in out): fails.append('clock not in the result')
rc, out, calls = scenario('the unit refuses update mode, and says why', refuse=True)
if rc == 0 or not any('fpvOS refused REBOOT (status -1): GPT 1: no usr_log partition' in l for l in out): fails.append(f'refusal: rc {rc}')
if 'install' in calls: fails.append('installed after a refusal')
server.shutdown()
print('PASS' if not fails else 'FAIL: ' + '; '.join(fails))
sys.exit(1 if fails else 0)
