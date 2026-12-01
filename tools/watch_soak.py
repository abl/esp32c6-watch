#!/usr/bin/env python3
# tools/watch_soak.py — stability harness (born fighting the #61 WiFi crash loop).
# Resets a watch N times, classifies each boot (wifi-panic/brick/download/alive),
# reports crash-rate + time-to-crash. The loop's measurement gate: 0% = stable.
# Companion to watchctl; `watchctl soak` wraps this (follow-up).
# Stability probe: reset a watch N times, classify each boot outcome, report a
# crash rate + time-to-crash. The measurement harness for the WiFi-crash loop.
# Usage: watch_soak.py <port> <trials> <watch_seconds_per_trial>
#
# A PASS means BOTH: (a) no crash class in any observed trial — wifi-panic,
# panic, brick, download-mode, reboot-loop (more than one boot banner in the
# window) — AND (b) every observed trial reached "[WIFI] ready" and
# "[NTP] synced" after its first boot banner (spec §5: stable includes reaching
# the network).
# Exit codes: 0 = clean; 1 = a crash or a missed WIFI+NTP (definite failure,
# wins even in a partial run); 2 = inconclusive (noport: port never opened;
# no-reset: no boot banner seen, so the reset never took; also harness or
# infrastructure errors such as a timeout, serial/OS error or bad arguments)
# with no definite failure to report.
#
# WINDOW LENGTH IS LOAD-BEARING (#65). The window must exceed the failure's
# latency or this harness reports "0% crash = stable" on firmware that crashes
# 100% of the time. Real latencies measured on this fleet:
#   #61 WiFi ppRxFragmentProc  ~2.2 s   (the 12 s default was born here — fine)
#   esp-rtos 0x2 task fault    4.5-15 s (12 s caught SOME boots, missed others)
#   same fault, idle variant   ~30-40 s (after NTP/weather/burst -> mesh handoff)
# A 12 s window scored a 4/4-panic build as 0/4 stable during the 2026-07-26
# investigation. Default is now 50 s to clear the slowest known signature; only
# shorten it deliberately, for a bug whose latency you have already measured.
import sys, time, subprocess, os, shutil
try:
    import serial
except Exception:
    print("pyserial required"); sys.exit(2)

PORT = "/dev/ttyACM3"
TRIALS = 5
WATCH_S = 50.0
# espflash from PATH (any host); ESPFLASH overrides. The old hardcoded
# /home/jp path only existed on one Linux box.
ESPFLASH = os.environ.get("ESPFLASH") or shutil.which("espflash")
if not ESPFLASH:
    print("espflash not found on PATH (set ESPFLASH=/path/to/espflash)"); sys.exit(2)

def reset():
    subprocess.run([ESPFLASH, "reset", "--port", PORT],
                   capture_output=True, timeout=30)

BANNER = b"ESP-ROM:esp32c6"

def classify(buf, outcome, t_event):
    """Score one trial's captured bytes -> (outcome, wifi_ok, ntp_ok, reboots).

    The WIFI/NTP markers count only AFTER the first boot banner, so output
    buffered from the previous boot (read before reset() took effect) cannot
    score a pass. Crash markers are checked on every line, deliberately: that
    errs toward failure. No banner at
    all means the reset never took: "no-reset", inconclusive. More than one
    banner on an otherwise-alive trial is a "reboot-loop", a crash."""
    reboots = buf.count(BANNER)
    if reboots == 0:
        # An observed crash outranks a reset that didn't take: the firmware
        # crashed, which is evidence either way. Only an otherwise-alive trial
        # with no banner is inconclusive.
        return (outcome if outcome != "alive" else "no-reset"), False, False, 0
    after = buf[buf.index(BANNER):]
    wifi_ok = b"[WIFI] ready" in after
    ntp_ok = b"[NTP] synced" in after
    if outcome == "alive" and reboots > 1:
        outcome = "reboot-loop"
    return outcome, wifi_ok, ntp_ok, reboots

def main():
    global PORT, TRIALS, WATCH_S
    # Parsed here (not at import) so bad args reach the exit-2 handler below.
    if len(sys.argv) > 1: PORT = sys.argv[1]
    if len(sys.argv) > 2: TRIALS = int(sys.argv[2])
    if len(sys.argv) > 3: WATCH_S = float(sys.argv[3])
    outcomes = []
    reached = []
    for i in range(TRIALS):
        try:
            p = serial.Serial(PORT, 115200, timeout=0.2)
        except Exception as e:
            print(f"trial {i+1}/{TRIALS}: port open failed ({e})")
            outcomes.append("noport"); reached.append(False); continue
        reset()
        t0 = time.time()
        buf = b""
        outcome = "alive"; t_event = None
        while time.time() - t0 < WATCH_S:
            ln = p.readline()
            if not ln: continue
            buf += ln
            s = ln.decode(errors="replace")
            if "ppRxFragmentProc" in s or ("Load access fault" in s):
                outcome = "wifi-panic"; t_event = time.time()-t0; break
            if "panicked" in s:
                outcome = "panic"; t_event = time.time()-t0; break
            if "Checksum failed" in s or "No bootable" in s:
                outcome = "brick"; t_event = time.time()-t0; break
            if "waiting for download" in s:
                outcome = "download-mode"; t_event = time.time()-t0; break
        p.close()
        outcome, wifi_ok, ntp_ok, reboots = classify(buf, outcome, t_event)
        reached.append(wifi_ok and ntp_ok)
        tag = (f"{outcome}" + (f" @{t_event:.1f}s" if t_event else "")
               + f" (boots={reboots}, wifi={'y' if wifi_ok else 'N'}, ntp={'y' if ntp_ok else 'N'})")
        print(f"trial {i+1}/{TRIALS}: {tag}")
        outcomes.append(outcome)

    from collections import Counter
    c = Counter(outcomes)
    print("=== summary ===")
    for k, v in c.most_common():
        print(f"  {k}: {v}/{TRIALS}")
    crashes = sum(c.get(k, 0) for k in
                  ("wifi-panic", "panic", "brick", "download-mode", "reboot-loop"))
    # A trial that never opened the port (noport) or never saw a boot banner
    # (no-reset) OBSERVED NOTHING. Counting it as a non-crash reported "0% =
    # stable" for a watch that was physically unplugged (seen 2026-07-26: 3/3
    # noport -> "0% stable"). Absence of evidence is not evidence of stability,
    # so these make the run INCONCLUSIVE — the same false-negative class as a
    # soak window shorter than the failure latency (#65).
    INCONCLUSIVE = ("noport", "no-reset")
    noport = c.get("noport", 0)
    noreset = c.get("no-reset", 0)
    skipped = noport + noreset
    observed = TRIALS - skipped
    missed = sum(1 for r, o in zip(reached, outcomes) if o not in INCONCLUSIVE and not r)
    if observed:
        print(f"CRASH RATE: {crashes}/{observed} = {100*crashes/observed:.0f}%"
              f"{f'  [{skipped} trial(s) NOT OBSERVED - excluded]' if skipped else ''}")
        print(f"REACHED WIFI+NTP: {observed - missed}/{observed}")
    # A definite failure outranks an inconclusive remainder.
    if crashes or missed:
        sys.exit(1)
    if observed == 0:
        print(f"INCONCLUSIVE: 0/{TRIALS} trials observed the device "
              f"(port never opened or reset never took — unplugged? held by another process?)")
        sys.exit(2)
    if skipped:
        print(f"WARNING: {noport} trial(s) could not open {PORT}, {noreset} saw no boot "
              f"banner after reset; this run is partial, not a clean pass.")
        sys.exit(2)

if __name__ == "__main__":
    # Exit 1 means "the firmware crashed or missed"; a harness/infrastructure
    # failure says nothing about the firmware, so it is inconclusive (2).
    try:
        main()
    except (subprocess.TimeoutExpired, serial.SerialException, OSError, ValueError) as e:
        print(f"INCONCLUSIVE: {type(e).__name__}: {e}")
        sys.exit(2)
