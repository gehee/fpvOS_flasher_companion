#!/usr/bin/env python3
"""Writes assets/zones.json from the web flasher's zones.js (tools/make-zones.py
there): the same tzdata zones, countries, POSIX TZ strings and old names, so
this app gives a goggle the time zone the page would. Usage:
  tools/zones-json.py ../fpvOS_flasher/zones.js assets/zones.json"""
import json, re, sys
text = open(sys.argv[1], encoding='utf-8').read()
def const(name):
    m = re.search(r'^export const %s = (.*);$' % name, text, re.M)
    return json.loads(m.group(1))
out = {'version': const('TZDATA_VERSION'), 'zones': const('ZONES'), 'links': const('LINKS')}
with open(sys.argv[2], 'w', encoding='utf-8') as f:
    json.dump(out, f, separators=(',', ':'), sort_keys=True)
    f.write('\n')
