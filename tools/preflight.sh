#!/usr/bin/env bash
# preflight — the gate that a green `cargo build` is NOT.
#
# ==========================================================================
# WHY THIS EXISTS
#
# `--features tts` was broken on `main` for hours while every build was green.
# A default-off cargo feature removes its own code from the compiler's view, so
# the only way to know gated code still compiles is to build it. #67's merge
# resolution silently dropped a function `voice_tts` calls twice, and nothing
# noticed because nothing ever built that combination.
#
# The second half is budgets. This firmware runs against two near-limit ceilings
# that a successful link does not prove you are safely inside:
#
#   * STACK: gap = _stack_start - _bss_end, asserted at BOOT against
#     STACK_FLOOR. Growing .bss silently steals stack — invisible in heap stats.
#     The floor is measured (61 KB = 5/5 boot panic, 73 KB = 0/5) and sat 15 KB
#     below reality for months while reading as healthy margin.
#   * ROM: high-water vs the region end. Sum-of-section-sizes UNDER-REPORTS by
#     ~11 KB here because it omits `.text_gap`, which is allocated region space.
#     The linker checks high-water, so that is what this checks.
#
# So: build every combination, and assert the budgets rather than print them.
# A check that cannot fail is not a check.
# ==========================================================================
#
# Usage:
#   tools/preflight.sh                       # everything (host tests + 5 distinct link combos)
#   tools/preflight.sh --fast                # host tests + check all 5 combos + link default & story,debug-console
#   tools/preflight.sh --check-only          # host tests + cargo check all 5 combos (skips ELF budgets)
#   tools/preflight.sh --skip-tests          # link/check combos only
#   tools/preflight.sh --tests-only          # host crates + board-consts audit only (fast)
#   tools/preflight.sh --only tts            # ONE combo ("default" for no features)
#   tools/preflight.sh --builder fambuild    # build on familiar, measure locally
#
# `--only` exists for CI: each combo is a full fat-LTO link (firmware.yml allows
# 30 min for ONE), so running them sequentially would blow any sane timeout.
# CI fans them out as a matrix, one combo per job, and they run in parallel.
#
# Exit codes: 0 all gates pass · 1 a gate failed · 2 usage/environment problem.
set -uo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO" || exit 2
# Where a LOCAL build lands. Cargo honours CARGO_TARGET_DIR, so this script must
# too: hardcoding `target` made every off-tree build (the fleet keeps target dirs
# under ~/.cache, out of the synced tree) report "no ELF to measure" after a
# GREEN link, and would have hidden memory.x from the ROM arm as well.
TARGET_DIR="${CARGO_TARGET_DIR:-target}"

# .cargo/config.toml is GITIGNORED (it holds WiFi/MQTT credentials), so every
# `git worktree add` checkout silently lacks it — and without it cargo builds
# for the HOST, which fails as 9 misleading esp-sync link errors AND silently
# adds ~21 host-only dependencies to Cargo.lock (a worktree agent nearly
# committed that poisoned lockfile as part of a "fix", 2026-08-25). Fail
# loudly here instead of letting either happen. fambuild is exempt only from
# the target half — the [env] credentials still come from this file — so the
# guard applies to both builders.
if [[ ! -f .cargo/config.toml ]]; then
  echo "preflight: no .cargo/config.toml in this checkout — it is gitignored and" >&2
  echo "does NOT follow git worktrees/clones. Without it cargo targets the HOST" >&2
  echo "(bogus esp-sync errors + host-only Cargo.lock poisoning). Run" >&2
  echo "tools/worktree-setup.sh (or copy .cargo/config.toml from the main checkout" >&2
  echo "~/Projects/esp32c6-watch/.cargo/config.toml). NEVER commit it (credentials)." >&2
  exit 2
fi

BUILDER=cargo
SKIP_TESTS=0
TESTS_ONLY=0
CHECK_ONLY=0
FAST=0
ONLY=
TRIPLE=riscv32imac-unknown-none-elf
BIN=esp32c6-watch

while [[ $# -gt 0 ]]; do
  case "$1" in
    --builder) BUILDER="$2"; shift 2 ;;
    --skip-tests) SKIP_TESTS=1; shift ;;
    --tests-only) TESTS_ONLY=1; shift ;;
    --check-only) CHECK_ONLY=1; shift ;;
    --fast) FAST=1; shift ;;
    --only) ONLY="$2"; shift 2 ;;
    -h|--help) sed -n '2,/^set /p' "$0" | sed '$d'; exit 0 ;;
    *) echo "preflight: unknown arg $1" >&2; exit 2 ;;
  esac
done

if [[ $(( TESTS_ONLY + CHECK_ONLY + FAST )) -gt 1 ]]; then
  echo "preflight: --tests-only, --check-only, and --fast are mutually exclusive" >&2
  exit 2
fi

FAILURES=()
note()  { printf '\n\033[1m== %s\033[0m\n' "$*"; }
pass()  { printf '  \033[32mPASS\033[0m  %s\n' "$*"; }
fail()  { printf '  \033[31mFAIL\033[0m  %s\n' "$*"; FAILURES+=("$1"); }
info()  { printf '        %s\n' "$*"; }

# --- tool discovery --------------------------------------------------------
CARGO=$(command -v cargo || echo "$HOME/.cargo/bin/cargo")
# The ELF budget parsers need `strtonum`, a GNU awk extension. BSD awk (macOS)
# lacks it, so prefer gawk and refuse to run ELF budget checks without it.
AWK=$(command -v gawk || command -v awk) || { echo "preflight: need awk" >&2; exit 2; }
# Only the link/budget path parses ELFs; --tests-only and --check-only work
# without nm/readelf or gawk's strtonum.
NM=
RE=
if [[ $TESTS_ONLY -eq 0 && $CHECK_ONLY -eq 0 ]]; then
  # Prefer the toolchain's llvm-nm/llvm-readelf when present; system binutils
  # reads these ELFs fine too.
  NM=$(command -v llvm-nm || command -v nm) || { echo "preflight: need nm" >&2; exit 2; }
  RE=$(command -v llvm-readelf || command -v readelf) || { echo "preflight: need readelf" >&2; exit 2; }
  "$AWK" 'BEGIN { exit !(strtonum("0x10") == 16) }' 2>/dev/null \
    || { echo "preflight: $AWK lacks strtonum — install GNU awk (macOS: brew install gawk)" >&2; exit 2; }
fi
# Host target for the crate tests: PREFLIGHT_HOST_TARGET overrides, else cargo's
# own host triple. Only needed when tests run (--skip-tests link runs skip it).
HOST_TARGET=
if [[ $SKIP_TESTS -eq 0 ]]; then
  HOST_TARGET="${PREFLIGHT_HOST_TARGET:-$("$CARGO" -vV 2>/dev/null | sed -n 's/^host: //p')}"
  [[ -n $HOST_TARGET ]] || { echo "preflight: cannot determine host target" >&2; exit 2; }
fi

# --- budget constants, PARSED FROM SOURCE so they cannot drift -------------
# STACK_FLOOR is the boot assert's own value; hardcoding it here would let the
# gate and the firmware disagree, which is the failure mode this file exists to
# prevent.
# NOTE: main.rs carries one STACK_FLOOR per board (cfg-split); the values are
# equal today (the C5's is PROVISIONAL, inheriting the C6 number until its own
# radio-up soak). This gate runs the C6 matrix, so it takes the C6 value — but
# if the consts ever DIVERGE, taking "the first grep hit" would silently gate
# one board against the other's floor. Fail loudly instead: at that point this
# script needs a --board argument, not a lucky ordering.
FLOORS=$(grep -oE 'const STACK_FLOOR: usize = [0-9]+ \* 1024' src/main.rs \
              | grep -oE '[0-9]+ \* 1024' | awk '{print $1 * 1024}' | sort -u)
if [[ -z "${FLOORS:-}" ]]; then
  echo "preflight: could not parse STACK_FLOOR from src/main.rs" >&2
  exit 2
fi
if [[ $(wc -l <<<"$FLOORS") -gt 1 ]]; then
  echo "preflight: main.rs has DIVERGING per-board STACK_FLOOR values ($(tr '\n' ' ' <<<"$FLOORS")) — this script gates one board and must be told which (add --board before trusting any verdict)" >&2
  exit 2
fi
STACK_FLOOR=$FLOORS

# ROM region comes from the GENERATED memory.x (build.rs widens it per #67), so
# this tracks whatever the build actually linked against rather than a constant
# that goes stale. In fambuild mode the generated memory.x lives on the build
# host, so read it there. Falls back to reporting-only if it cannot be found.
#
# Emits "base length" (decimal) for the ROM region — BOTH parsed, because the
# base is a CHIP fact, not a constant of this script (#cyd-c5: the window was
# hardcoded 0x42000000..0x42800000, the C6's map; a C5 arm would have measured
# flash high-water against the WRONG window and still printed a verdict —
# nebula's finding: the ROM arm computed from zero matching sections and
# passed). Cached after the first call: one matrix run links one board, so the
# region cannot change mid-run.
ROM_REGION_CACHE=""
rom_region() {
  if [[ -z "$ROM_REGION_CACHE" ]]; then
    local line=""
    if [[ "$BUILDER" == "fambuild" ]]; then
      line=$(ssh familiar "grep -h -oE 'ROM : ORIGIN =[^,]+, LENGTH = [^,]+' \
            \$HOME/fambuild/$(basename "$REPO")/target/$TRIPLE/release/build/esp-hal-*/out/memory.x \
            \$HOME/fambuild/$(basename "$REPO")/target/$TRIPLE/release/build/esp-hal/*/out/memory.x \
            2>/dev/null | head -1" 2>/dev/null)
    else
      local mx
      mx=$(find "$TARGET_DIR" -path '*esp-hal*' -name memory.x 2>/dev/null | head -1)
      [[ -n "$mx" ]] && line=$(grep -oE 'ROM : ORIGIN =[^,]+, LENGTH = [^,]+' "$mx" | head -1)
    fi
    [[ -z "$line" ]] && return 1
    # "ROM : ORIGIN = 0x42000000 + 0x20, LENGTH = 0x600000 - 0x20" — take the
    # first hex of each side; the alignment nudge cancels at region scale.
    local base len
    base=$(grep -oE '0x[0-9A-Fa-f]+' <<<"${line%%,*}" | head -1)
    len=$(grep -oE '0x[0-9A-Fa-f]+' <<<"${line#*LENGTH}" | head -1)
    [[ -z "$base" || -z "$len" ]] && return 1
    ROM_REGION_CACHE="$(( base )) $(( len ))"
  fi
  printf '%s\n' "$ROM_REGION_CACHE"
  return 0
}

# --- measurement -----------------------------------------------------------
# Emits "gap rom_used rom_end" for an ELF. rom_used/rom_end are 0 when the ROM
# region cannot be parsed — the caller treats that as report-only, never PASS.
measure() {
  local elf="$1" base=0 len=0
  read -r base len <<<"$(rom_region || echo '0 0')"
  "$NM" "$elf" 2>/dev/null | "$AWK" '
    / _bss_end$/     { b = strtonum("0x" $1) }
    / _stack_start$/ { s = strtonum("0x" $1) }
    END { printf "%d ", s - b }'
  "$RE" -S -W "$elf" 2>/dev/null | "$AWK" -v base="$base" -v len="$len" '
    /^  \[/ {
      a = strtonum("0x" $4); z = strtonum("0x" $6)
      if (base > 0 && a >= base && a < base + len && z > 0 && a + z > m) m = a + z
    }
    END { printf "%d %d\n", (m ? m - base : 0), (len ? base + len : 0) }'
}

# --- host crates -----------------------------------------------------------
# `cargo test --workspace` does NOT work here: the workspace root member is the
# FIRMWARE crate, so --workspace builds it for the host and dies inside esp-sync
# with "cannot find module or crate `riscv`" — nothing to do with the crate under
# test. And even with -p, --target is required, because .cargo/config.toml
# defaults the target to riscv and a bare `cargo test` then fails with "can't
# find crate for `test`". Both messages point away from the real cause.
if [[ $SKIP_TESTS -eq 0 ]]; then
  note "host crate tests (batched -p, host target — see the comment above)"
  # Discover pure-logic host crates instead of hardcoding, so a new one is
  # covered on day one. Portable discovery (bash 3.2 safe, no GNU find/mapfile):
  # `find -printf` made this list EMPTY on macOS — every run then "passed" with
  # 0 host tests.
  CRATES=()
  for m in crates/*/Cargo.toml; do
    [[ -f $m ]] || continue
    d=${m%/Cargo.toml}
    c=${d##*/}
    # Exclude non-pure-logic crates from host tests:
    # - i-slint-renderer-software: vendored Slint renderer fork, excluded from workspace.
    # - watch-ui: Slint UI crate (compiled for the MCU target via slint-build, not pure host logic).
    [[ "$c" == "i-slint-renderer-software" || "$c" == "watch-ui" ]] && continue
    CRATES+=("$c")
  done
  TOTAL=0
  if [[ ${#CRATES[@]} -eq 0 ]]; then
    fail "host tests: discovered 0 pure-logic crates under crates/"
  else
    pkg_args=()
    for c in "${CRATES[@]}"; do
      pkg_args+=(-p "$c")
    done
    # Single cargo invocation compiles and links all host crates in parallel
    # (one cargo startup + shared dep graph) instead of N sequential runs.
    # --no-fail-fast ensures one failing crate does not hide other failures.
    out=$("$CARGO" test --target "$HOST_TARGET" --no-fail-fast "${pkg_args[@]}" 2>&1)
    rc=$?
    has_results=0
    grep -q '^test result:' <<<"$out" && has_results=1

    if [[ $has_results -eq 0 ]]; then
      fail "host tests: build/test error (exit $rc, no 'test result' lines)"
      grep -E '^error' <<<"$out" | head -8 | sed 's/^/        /'
    else
      # Attribute every `test result:` line back to its crate using Cargo's
      # `Running ... (<path>)` and `Doc-tests <ident>` headers. POSIX-awk only
      # (works on macOS BSD awk, mawk, and gawk) and bash 3.2 safe (no assoc arrays).
      crates_str="${CRATES[*]}"
      summary=$("$AWK" -v crates="$crates_str" '
        BEGIN {
          n = split(crates, list, " ")
          for (i = 1; i <= n; i++) {
            c = list[i]
            known[c] = 1
            u = c
            gsub(/-/, "_", u)
            by_ident[u] = c
          }
          cur = ""
          last_crate = ""
        }
        /^[[:space:]]*Running / {
          cur = ""
          p = $0
          if (index(p, "(") > 0) {
            sub(/^[^(]*\(/, "", p)
            sub(/\)[[:space:]]*$/, "", p)
            # Cargo 1.100+ build-dir layout: .../build/<crate>/<hash>/out/<bin>-<hash>
            if (p ~ /\/build\/[^\/]+\/[^\/]+\/out\//) {
              cand = p
              sub(/^.*\/build\//, "", cand)
              sub(/\/.*$/, "", cand)
              if (cand in known) cur = cand
            }
            # Classic Cargo deps/ layout: .../deps/<crate_ident>-<hexhash>
            if (cur == "") {
              if (last_crate != "" && $0 ~ /^[[:space:]]*Running tests\//) {
                cur = last_crate
              } else {
                base = p
                sub(/^.*\//, "", base)
                sub(/-[0-9a-fA-F]+$/, "", base)
                if (base in by_ident) {
                  cur = by_ident[base]
                } else if (base in known) {
                  cur = base
                }
              }
            }
          }
          if (cur != "") last_crate = cur
          next
        }
        /^[[:space:]]*Doc-tests / {
          ident = $2
          if (ident in by_ident) {
            cur = by_ident[ident]
          } else if (ident in known) {
            cur = ident
          } else {
            cur = ""
          }
          if (cur != "") last_crate = cur
          next
        }
        /^test result:/ {
          # `test result: ok. 12 passed; 0 failed; ...` -> f[4]=passed, f[6]=failed
          split($0, f, /[ ;]+/)
          key = (cur != "") ? cur : "__unknown__"
          passed[key] += f[4] + 0
          failed[key] += f[6] + 0
          nres[key] += 1
          if ($0 ~ /^test result: FAILED/) any_fail[key] = 1
          next
        }
        END {
          for (i = 1; i <= n; i++) {
            c = list[i]
            printf "%s %d %d %d %d\n", c, passed[c]+0, failed[c]+0, nres[c]+0, any_fail[c]+0
          }
          if (nres["__unknown__"] + 0 > 0) {
            printf "__unknown__ %d %d %d %d\n", passed["__unknown__"]+0, failed["__unknown__"]+0, nres["__unknown__"]+0, any_fail["__unknown__"]+0
          }
        }
      ' <<<"$out")

      crate_failed=0
      while read -r c np nf nres cfail; do
        [[ -n "$c" ]] || continue
        if [[ "$c" == "__unknown__" ]]; then
          fail "host tests: $nres unattributed 'test result' line(s) in cargo output ($np/$((np + nf)))"
          crate_failed=1
          continue
        fi
        if [[ $cfail -ne 0 || $nf -gt 0 ]]; then
          fail "$c: tests failed ($np/$((np + nf)))"
          crate_failed=1
        elif [[ $nres -eq 0 ]]; then
          fail "$c: no 'test result' lines in cargo output"
          crate_failed=1
        elif [[ $np -eq 0 ]]; then
          fail "$c: ran 0 tests ($np/$((np + nf)))"
          crate_failed=1
        else
          pass "$c: $np/$((np + nf))"
          TOTAL=$(( TOTAL + np ))
        fi
      done <<<"$summary"

      # Fail closed on any cargo/compiler error, FAILED summary, or non-zero exit
      # code even if per-crate counts looked green (e.g., a binary aborted mid-run
      # or one crate failed to compile while others ran).
      if grep -qE '^error' <<<"$out"; then
        if [[ $crate_failed -eq 0 ]]; then
          fail "host tests: cargo test reported error (exit $rc)"
        fi
        grep -E '^error' <<<"$out" | head -8 | sed 's/^/        /'
      elif grep -qE '^test result: FAILED' <<<"$out" && [[ $crate_failed -eq 0 ]]; then
        fail "host tests: FAILED test result in cargo output (exit $rc)"
      elif [[ $rc -ne 0 && $crate_failed -eq 0 ]]; then
        fail "host tests: cargo test exited $rc"
      fi
    fi
  fi
  info "total: $TOTAL host tests across ${#CRATES[@]} crates"
  # Zero is a failure, not a pass: an empty crate list or a test-count parse
  # that silently finds nothing must never read as green.
  [[ ${#CRATES[@]} -gt 0 && $TOTAL -gt 0 ]] || fail "host tests: discovered ${#CRATES[@]} crates, ran $TOTAL tests"

  # #92: every non-pin board constant has a real reader (pins are documentation
  # of record by design; see src/board/mod.rs). Text scan, no build: cheap.
  note "board constants (#92)"
  if audit=$(tools/board-consts-audit.sh 2>&1); then
    pass "${audit##*$'\n'}"
  else
    fail "board constants with no reader: $(grep -c '^UNREAD' <<<"$audit") (tools/board-consts-audit.sh)"
    grep -E '^(UNREAD|UNKNOWN)' <<<"$audit" | head -8 | sed 's/^/        /'
  fi
fi

# --- link every feature combination ---------------------------------------
# The whole point: a default-off feature's code is invisible to the compiler
# until something builds with it enabled.
if [[ $TESTS_ONLY -eq 1 ]]; then
  note "verdict (tests only)"
  if [[ ${#FAILURES[@]} -eq 0 ]]; then pass "host tests green"; exit 0; fi
  printf '  \033[31m%d failed\033[0m\n' "${#FAILURES[@]}"
  exit 1
fi

# The two #75 diagnostic features ride together in ONE combo rather than two.
# They must be here at all — a gated feature nothing builds is exactly the rot
# this script was written to catch (see the `--features tts` story in the header)
# — but each entry is a full fat-LTO link, so pairing them buys both for the
# price of one and additionally proves they compose: `heap-forensics` allocates
# inside `log_heap` while `heap-hooks` counts every allocation, so building them
# together is the case most likely to break.
# `story` combos are here for the same reason: a default-off feature's code is
# invisible until something links it, so leaving `story` out of this list would
# let it rot exactly as `tts` once did. `story,debug-console` is the thinnest
# stack-margin combination in the tree because `story` and `debug-console` add
# additive `.bss` on top of `default`.
# NOTE feature lists here are ADDITIVE to `default`, and `tts` is IN `default`
# (2026-07-29). So "" / "debug-console" / "story" / "story,debug-console"
# ALREADY include `tts`. The 4 literal duplicates ("tts", "tts,debug-console",
# "story,tts", "story,tts,debug-console") were pruned from the default matrix to
# avoid 4 redundant fat-LTO links; `--only tts` or `--only tts,debug-console`
# still works if passed explicitly. `--no-default-features` is how you measure
# WITHOUT `tts`.
COMBOS=("" "debug-console" "heap-hooks,heap-forensics" "story" "story,debug-console")
# In --fast mode, all distinct combos are compile-checked via `cargo check`, and
# full fat-LTO link + ELF budget gates run on the shipping image (`default`) and
# the thinnest stack-margin image (`story,debug-console`).
FAST_LINK_COMBOS=("" "story,debug-console")

# NEVER-SHIP features must not appear in the gated matrix. `story-stub-slots` forces
# the character page's worst frame so the 512 pool rung can be measured at all — it is
# not inert test code, it makes the watch permanently render the crash regime. A
# Cargo.toml comment cannot stop it drifting into the matrix; this can. The
# deploy-time twin lives in `watchctl` (`refuse_if_never_ship`), which is the check
# that matters, because preflight is run by a person and deploy is what puts bytes on
# a wrist.
for _c in "${COMBOS[@]}" "${FAST_LINK_COMBOS[@]}"; do
  case ",$_c," in
    *,story-stub-slots,*|*"story-stub-slots"*)
      echo "preflight: REFUSING — combo '$_c' contains a never-ship feature" >&2
      exit 2 ;;
  esac
done

CHECK_COMBOS=()
LINK_COMBOS=("${COMBOS[@]}")
if [[ $CHECK_ONLY -eq 1 ]]; then
  CHECK_COMBOS=("${COMBOS[@]}")
  LINK_COMBOS=()
elif [[ $FAST -eq 1 ]]; then
  CHECK_COMBOS=("${COMBOS[@]}")
  LINK_COMBOS=("${FAST_LINK_COMBOS[@]}")
fi

if [[ -n "$ONLY" ]]; then
  # "default" is the human name for the empty feature set.
  [[ "$ONLY" == "default" ]] && ONLY=""
  if [[ $CHECK_ONLY -eq 1 ]]; then
    CHECK_COMBOS=("$ONLY")
    LINK_COMBOS=()
  elif [[ $FAST -eq 1 ]]; then
    CHECK_COMBOS=("$ONLY")
    LINK_COMBOS=("$ONLY")
  else
    LINK_COMBOS=("$ONLY")
  fi
fi

if [[ ${#CHECK_COMBOS[@]} -gt 0 ]]; then
  note "check combos (cargo check --bin $BIN)"
  for feat in "${CHECK_COMBOS[@]}"; do
    label=${feat:-default}
    args=(check --bin "$BIN")
    [[ -n "$feat" ]] && args+=(--features "$feat")
    if [[ "$BUILDER" == "fambuild" ]]; then
      out=$(fambuild "${args[@]}" 2>&1)
      rc=$?
    else
      out=$("$CARGO" "${args[@]}" 2>&1)
      rc=$?
    fi
    if [[ $rc -ne 0 ]] || grep -qE '^error' <<<"$out"; then
      fail "$label (check): check failed"
      grep -E '^error' <<<"$out" | head -4 | sed 's/^/        /'
    else
      pass "$label (check): compiles"
    fi
  done
  if [[ $CHECK_ONLY -eq 1 ]]; then
    info "NOTE: --check-only skips --release links and ELF stack/ROM/WSIGIL budget gates."
  fi
fi

if [[ ${#LINK_COMBOS[@]} -gt 0 ]]; then
if [[ $FAST -eq 1 ]]; then
  note "link combos + budgets — --fast (floor $STACK_FLOOR B)"
else
  note "link combos + budgets (floor $STACK_FLOOR B)"
fi
printf '        %-24s %10s %10s %12s\n' COMBO 'STACK GAP' MARGIN 'ROM FREE'

for feat in "${LINK_COMBOS[@]}"; do
  label=${feat:-default}
  args=(build --release --bin "$BIN")
  [[ -n "$feat" ]] && args+=(--features "$feat")

  if [[ "$BUILDER" == "fambuild" ]]; then
    out=$(fambuild "${args[@]}" 2>&1)
    rc=$?
    # fambuild builds on familiar; bring the ELF back so the budgets are
    # measured from the artifact that was actually linked.
    # `~` not `$HOME`: OpenSSH 9+ scp speaks SFTP, which expands a tilde but
    # NOT shell variables — with $HOME the copy silently fails and every budget
    # measures 0, which reads as "below the floor" rather than "no artifact".
    remote="~/fambuild/$(basename "$REPO")/target/$TRIPLE/release/$BIN"
    elf=$(mktemp)
    if ! scp -q "familiar:$remote" "$elf"; then
      fail "$label: could not fetch the remote ELF ($remote)"
      continue
    fi
  else
    out=$("$CARGO" "${args[@]}" 2>&1)
    rc=$?
    elf="$TARGET_DIR/$TRIPLE/release/$BIN"
  fi

  if [[ $rc -ne 0 ]] || grep -qE '^error' <<<"$out"; then
    fail "$label: link failed"
    grep -E '^error|overflowed by' <<<"$out" | head -4 | sed 's/^/        /'
    continue
  fi
  [[ -f "$elf" ]] || { fail "$label: no ELF to measure"; continue; }

  read -r gap rom_used rom_end <<<"$(measure "$elf")"
  # Guard against measuring nothing: an unreadable ELF yields gap 0, which would
  # otherwise be reported as a stack-floor violation and send someone trimming
  # the heap to fix a broken scp.
  if [[ "${gap:-0}" -le 0 ]]; then
    fail "$label: could not read _bss_end/_stack_start from the ELF (measured gap ${gap:-?})"
    continue
  fi
  # #67/#101: the C6 image fits only because build.rs widens esp-hal's ROM region to the 6 MiB
  # partition. Assert the region this link actually used, so an unwidened 4 MiB cap (cargo
  # 1.100's build-dir layout did exactly that) is named for what it is, never read as code growth.
  read -r _rom_base rom_len <<<"$(rom_region || echo '0 0')"
  if [[ "${rom_len:-0}" -ne $(( 0x600000 )) ]]; then
    fail "$label: ROM region LENGTH is $(printf '0x%x' "${rom_len:-0}"), not the widened 0x600000 (#67/#101)"
    continue
  fi
  # The build STAMP must MATCH THE TREE, not merely be present.
  #
  # Presence alone was the weaker check. `crates/**` was missing from build.rs's
  # `rerun-if-changed` set, so an edit there produced new bytes wearing the
  # PREVIOUS label — and if `crates/` was the only dirt, git called the tree clean
  # and the watch reported a clean HEAD hash with no `*`. A dirty build wearing a
  # clean label.
  #
  # The fix declared the missing paths. This check exists because that fix cannot
  # be PROVEN complete: cargo's own dep-info (`<bin>.d`) reproduces the hole
  # mechanically, but it is blind to the vendored Slint renderer entirely — that
  # crate is `exclude`d from the workspace and reaches the build through
  # `[patch.crates-io]`, so it appears in no dep list at all. Also absent from
  # `.d`: linkall.x/memory.x, partitions.csv, Cargo.lock, rust-toolchain.toml, and
  # every dependency build script's own inputs (`.cargo/config.toml`'s ESP_LOG
  # feeds esp-println's build script and changes the binary leaving no trace).
  #
  # So ANY answer of the form "here is the list of inputs" has the same failure
  # mode as the original bug: right until someone adds an input. Comparing the
  # shipped bytes against the tree is immune to every input nobody enumerated,
  # and retires the class instead of the instance.
  #
  # DRIFT WARNING: the two commands below MUST stay identical to
  # `build.rs::stamp_build_sigil`. Only the HASH is compared, not the name — the
  # name is a pure function of the hash, so a hash match is sufficient and avoids
  # duplicating the word tables here.
  # ONE implementation, shared with build.rs and fambuild — see tools/build_hash.sh.
  # A recomputation that drifted from the baked-in one would fail this check
  # spuriously, which is worse than not checking.
  # FAIL CLOSED. The first version of this read
  #   stamp_want_hash="$(bash tools/build_hash.sh 2>/dev/null || true)"
  # which swallowed EVERY failure — script missing, script broken, git absent,
  # permission denied — into an empty string, and an empty string made the
  # comparison false. The gate was therefore skipped silently, with no output at
  # all. The worry had been that it would cry wolf and get disabled; the actual
  # behaviour was the opposite and worse: it would never bark and nobody would
  # notice it had stopped. The rest of this script fails closed on exactly this
  # class ("could not fetch the remote ELF"), and so does smol's equivalent, which
  # refuses to package an image whose stack was never measured.
  #
  # Three states, distinguished:
  #   script unusable        -> FAIL (we cannot know, so we do not pass)
  #   script says "no git"   -> a real answer; the image must agree ("unknown")
  #   script returns a hash  -> must match the image, or the stamp is stale
  # PIPE-FREE on purpose. The first version piped `strings -a | grep -q`, and
  # under `pipefail` that FAILS ON SUCCESS: grep -q exits at the first match and
  # closes the pipe, strings dies of SIGPIPE (141), and the pipeline reports
  # failure precisely because the marker was found early. Verified by bash -x on
  # the first real fambuild-mode run — where stamp_got had ALREADY extracted the
  # full stamp two lines above the "no stamp" verdict. grep -a reads the ELF
  # itself: no pipe, no SIGPIPE, no lie. (And a confession the trace forced: this
  # gate shipped bash -n'd but never EXECUTED in fambuild mode — the acceptance
  # run was its first, which is the exact unexecuted-gate sin it polices.)
  stamp_got=$(grep -a -o 'WSIGIL:[^|]*|[^|]*|v[0-9][0-9.]*' "$elf" 2>/dev/null | head -1)
  stamp_got_hash=$(printf '%s' "$stamp_got" | cut -d'|' -f2)
  if [[ ! -f "$REPO/tools/build_hash.sh" ]]; then
    fail "$label: tools/build_hash.sh is missing, so the build-stamp gate cannot \
run. It is the single implementation shared by build.rs, this script and fambuild \
— if it is absent here it is absent from the build too, and every image is \
stamped 'no-git'."
  elif ! stamp_want_hash=$(bash "$REPO/tools/build_hash.sh" 2>&1); then
    fail "$label: tools/build_hash.sh failed (${stamp_want_hash:-no output}), so \
the build stamp cannot be verified."
  elif [[ -z "$stamp_got_hash" ]]; then
    : # absence is caught by the WSIGIL presence check below, with its own message
  elif [[ -z "$stamp_want_hash" ]]; then
    # No git in this tree. That is a legitimate state (source tarball), but then
    # the image must SAY so rather than carry a hash from somewhere else.
    if [[ "$stamp_got_hash" != "unknown" ]]; then
      fail "$label: no git in this tree, yet the image claims hash \
'$stamp_got_hash' — it was built from a different tree than the one being measured."
    fi
  elif [[ "$stamp_want_hash" != "$stamp_got_hash" ]]; then
    fail "$label: build sigil is STALE — the image says '$stamp_got_hash' but the \
tree is '$stamp_want_hash'. If the image says 'unknown' and came from a REMOTE \
build, the cause is a missing WATCH_BUILD_HASH (fambuild excludes /.git, so \
build.rs cannot see git on the build host) — NOT a missing rerun-if-changed. \
Otherwise build.rs did not re-run for an input it does not declare; find it and \
add it to the list in stamp_build_sigil()."
  fi

  # The build STAMP must be present in every image. `#[used]` stops LLVM's DCE
  # but NOT the ELF linker's --gc-sections, and nothing passes that flag today —
  # so the marker survives only because no one garbage-collects sections. #67
  # (ROM ceiling) makes adding --gc-sections an attractive future diet, and the
  # failure would be silent: the flash tooling would just stop printing a sigil
  # and every image would look like a pre-stamp build. This is the one check that
  # cannot rot, because it reads the shipped bytes.
  if ! grep -aq 'WSIGIL:' "$elf"; then
    fail "$label: no WSIGIL build stamp in the ELF — \`#[used]\` on src/net/sigil.rs::BUILD_STAMP was defeated (a new --gc-sections link arg is the likely cause). Without it, flash/OTA cannot report which image it wrote."
  fi

  margin=$(( gap - STACK_FLOOR ))
  if [[ "$rom_end" -gt 0 ]]; then
    # rom_used is already region-relative (measure subtracts the parsed base),
    # so free is just LENGTH - used — no hardcoded base (#cyd-c5).
    read -r _rr_base _rr_len <<<"$(rom_region)"
    rom_free=$(( _rr_len - rom_used ))
    rom_txt="$rom_free"
  else
    rom_txt="(unknown)"
  fi
  printf '        %-24s %10d %+10d %12s\n' "$label" "$gap" "$margin" "$rom_txt"

  # The assertions. A boot-time panic is a worse place to learn this.
  if [[ "$gap" -lt "$STACK_FLOOR" ]]; then
    fail "$label: stack gap $gap B is BELOW the $STACK_FLOOR B floor — the watch \
will panic at boot. Trim the MAIN heap_allocator! to grow the stack; do NOT \
lower the floor (it is measured, not chosen)."
  else
    pass "$label: links, stack margin +$margin B"
  fi
done
fi

# --- verdict ---------------------------------------------------------------
if [[ $CHECK_ONLY -eq 1 ]]; then
  note "verdict (check only — ELF stack/ROM budgets skipped)"
elif [[ $FAST -eq 1 ]]; then
  note "verdict (fast)"
else
  note "verdict"
fi
if [[ ${#FAILURES[@]} -eq 0 ]]; then
  if [[ $CHECK_ONLY -eq 1 ]]; then
    pass "host tests + check combos green (ELF budgets skipped)"
  elif [[ $FAST -eq 1 ]]; then
    pass "all --fast gates green"
  else
    pass "all gates green"
  fi
  exit 0
fi
printf '  \033[31m%d gate(s) failed:\033[0m\n' "${#FAILURES[@]}"
for f in "${FAILURES[@]}"; do printf '    - %s\n' "$f"; done
exit 1
