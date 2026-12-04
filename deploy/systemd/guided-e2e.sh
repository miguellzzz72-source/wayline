#!/usr/bin/env bash
# REQ: OPS-001 (T7.6 AC) — install.sh's questions, without installing anything: answers fed on
# stdin with --interactive --config-only, and every resulting config passes `wayline config
# check`. Also: Enter at the first question gives the usual starter config, and without a
# terminal nothing is asked. Ends with portwait-test.sh (the wait for port 53, OPS-004).
# Usage: deploy/systemd/guided-e2e.sh [path/to/wayline]   (default: target/debug/wayline)
set -euo pipefail
# The assertions below are English: keep the installer in its English catalog whatever the
# machine running the test has in LANG (--lang in one run can still pick another language).
export WAYLINE_LANG=en
cd "$(dirname "$0")/../.."
B=${1:-target/debug/wayline}
E=$(mktemp -d)
trap 'rm -rf "$E"' EXIT
fail() {
  echo "FAIL: $*"
  [ -n "${GITHUB_ACTIONS:-}" ] && echo "::error title=guided-e2e::FAIL: $*"
  exit 1
}
n=0
# answers (one per line) → a config that must pass `config check`; prints the file name. It runs
# inside `$(...)`, so what a failure prints goes to stderr: on stdout it would be swallowed into the
# caller's variable, and the step would end with no FAIL line.
run() { # name answers
  local f="$E/$1.toml"
  printf '%b' "$2" | sh deploy/systemd/install.sh --interactive --config-only "$f" > "$E/$1.out" 2>&1 \
    || { cat "$E/$1.out"; fail "$1: install.sh exited non-zero"; } >&2
  [ -f "$f" ] || { cat "$E/$1.out"; fail "$1: no config written"; } >&2
  "$B" config check "$f" > "$E/$1.check" 2>&1 || { cat "$f" "$E/$1.check"; fail "$1: config check"; } >&2
  n=$((n + 1))
  echo "$f"
}

# Enter at the first question: the usual starter config.
f=$(run defaults '\n')
cmp -s "$f" deploy/compose/wayline.toml || fail "Enter at the first question didn't give the starter config"

# The guided path. Answers in order: walk (2), builds, upstreams [+ address [+ TLS name]],
# lists, listen [+ address], resolved, admin [+ user, password, again], days, detail, confirm.
f=$(run guided-defaults '2\n\n\n\n\n\n\n\n\n\ny\n')
grep -q 'url = "tls://1.1.1.1:853"' "$f" && grep -q 'name = "hagezi-pro"' "$f" || { cat "$f"; fail "guided defaults"; }
for up in 1 2 3 4 5 6 7; do
  run "up-$up" "2\n1\n$up\n\n\n\n\n\n\ny\n" >/dev/null
done
# The mainland-China pair (9): AliDNS as plain DNS (its provider documents the free service as UDP and
# TCP only, as the preset lists it): two servers, no TLS name; one DNSPod server over TLS, its DoT name
# (dot.pub) looked up through its own plain resolver; the group races the three.
f=$(run up-alibaba-tencent '2\n1\n9\n\n\n\n\n\n\ny\n')
{ grep -q 'name = "alibaba"' "$f" && grep -q 'url = "udp://223.5.5.5"' "$f" \
  && grep -q 'name = "alibaba-2"' "$f" && grep -q 'url = "udp://223.6.6.6"' "$f"; } || { cat "$f"; fail "Alibaba upstreams"; }
if grep -q 'tls://223\.' "$f" || grep -q 'alidns\.com' "$f"; then cat "$f"; fail "Alibaba upstreams: encrypted, which AliDNS's free service isn't documented to be"; fi
grep -q 'name = "tencent"' "$f" && grep -q 'url = "tls://dot.pub:853"' "$f" \
  && grep -q 'bootstrap = \["119.29.29.29"\]' "$f" || { cat "$f"; fail "Tencent upstream"; }
grep -q 'members = \["alibaba", "alibaba-2", "tencent"\]' "$f" && grep -q 'strategy = "fastest"' "$f" || { cat "$f"; fail "Alibaba and Tencent together"; }
[ "$(grep -c '^\[\[upstream\]\]' "$f")" = 3 ] || { cat "$f"; fail "Alibaba and Tencent together: not two and one"; }
f=$(run custom-tls '2\n2\n8\ntls://192.0.2.53\ndns.example.net\n0\n2\n192.0.2.10\nn\n1\n30\n2\ny\n')
grep -q 'tls_server_name = "dns.example.net"' "$f" || { cat "$f"; fail "custom TLS upstream"; }
grep -q 'addr = "192.0.2.10:53"' "$f" || { cat "$f"; fail "listen address"; }
grep -q '\[\[list\]\]' "$f" && fail "lists were written for 'none'"
grep -q 'privacy_level = 2' "$f" && grep -q 'retention_days = 30' "$f" || { cat "$f"; fail "query log"; }
f=$(run custom-plain '2\n\n8\n192.168.1.1\n1 2 3 4 5 6\n\n\n\n\n\ny\n')
grep -q 'url = "udp://192.168.1.1"' "$f" || { cat "$f"; fail "plain custom upstream"; }
[ "$(grep -c '^\[\[list\]\]' "$f")" = 6 ] || { cat "$f"; fail "six lists"; }
# REQ: OPS-004 — the upstream menu keeps its numbers from one version to the next, so an answer
# stream fed with --interactive gets the choice it was written for: 7 is plain Cloudflare and Quad9
# and 8 your own server, as before; a choice added later takes the next number (9: AliDNS and
# DNSPod). The menu says so in both languages.
f=$(run menu-7 '2\n1\n7\n\n\n\n\n\n\ny\n')
{ grep -q 'url = "udp://1.1.1.1"' "$f" && grep -q 'url = "udp://9.9.9.9"' "$f" \
  && [ "$(grep -c '^\[\[upstream\]\]' "$f")" = 2 ]; } \
  || { cat "$f"; fail "ops_004_upstream_menu_numbers_are_stable: 7 isn't plain Cloudflare and Quad9"; }
f=$(run menu-8 '2\n1\n8\n192.0.2.53\n\n\n\n\n\n\ny\n')
{ grep -q 'name = "mine"' "$f" && grep -q 'url = "udp://192.0.2.53"' "$f"; } \
  || { cat "$f"; fail "ops_004_upstream_menu_numbers_are_stable: 8 isn't your own server"; }
f=$(run menu-9 '2\n1\n9\n\n\n\n\n\n\ny\n')
{ grep -q 'url = "udp://223.5.5.5"' "$f" && grep -q 'url = "udp://223.6.6.6"' "$f" && grep -q 'url = "tls://dot.pub:853"' "$f" \
  && [ "$(grep -c '^\[\[upstream\]\]' "$f")" = 3 ]; } \
  || { cat "$f"; fail "ops_004_upstream_menu_numbers_are_stable: 9 isn't AliDNS and DNSPod"; }
# REQ: OPS-004 — and 9 says which of the two is plain DNS and which is encrypted.
for line in '   7) Cloudflare and Quad9, plain DNS' '   8) Your own server' '   9) Alibaba (AliDNS, plain DNS) and Tencent (DNSPod, encrypted), whichever is faster'; do
  grep -qF -- "$line" "$E/menu-9.out" || { cat "$E/menu-9.out"; fail "ops_004_upstream_menu_numbers_are_stable: the menu has no '$line'"; }
done
printf '2\n1\n9\n\n\n\n\n\n\nn\n' | sh deploy/systemd/install.sh --lang zh-Hans --interactive --config-only "$E/menu-zh.toml" > "$E/menu-zh.out" 2>&1 \
  || { cat "$E/menu-zh.out"; fail "ops_004_upstream_menu_numbers_are_stable: zh-Hans: install.sh exited non-zero"; }
for line in '   7) Cloudflare 和 Quad9，明文 DNS' '   8) 你自己的服务器' '   9) 阿里（AliDNS，明文 DNS）和腾讯（DNSPod，加密），取较快的一个'; do
  grep -qF -- "$line" "$E/menu-zh.out" || { cat "$E/menu-zh.out"; fail "ops_004_upstream_menu_numbers_are_stable: the zh-Hans menu has no '$line'"; }
done
echo "ok ops_004_upstream_menu_numbers_are_stable"
# REQ: OPS-004 — the upstream menu says what the installer writes, in English and in Chinese. For each
# choice but 8 (your own server: what was typed), the menu line is held against the upstreams written:
#   - a line that says "encrypted" (加密) and not "plain" (明文) writes only tls://, https://, h3:// or
#     quic:// upstreams, and any plain one (udp://, tcp://) is written only where the line says plain;
#   - a line that says plain writes one, and a line that says encrypted writes at least one encrypted one;
#   - no upstream is written over a transport that the preset catalog (presets/upstreams.toml, which
#     follows each provider's own documentation) doesn't list for the provider at that address, so a
#     choice can't call a provider encrypted when the catalog lists it as plain DNS only.
menu_claims_check() { # install.sh: prints each claim that doesn't hold and, if all do, "checked N choices"
  local inst=$1 lang enc pl n out cfg line url sc host known ok enc_n plain_n says_enc says_pl bad=0 checked=0
  awk '/^id = "/ { id = $3; gsub(/"/, "", id) }
       /^ *\{ url = "/ { u = $0; sub(/^.*url = "/, "", u); sub(/".*$/, "", u)
         split(u, a, "://"); h = a[2]; sub(/\/.*/, "", h)
         if (h ~ /^\[/) { sub(/^\[/, "", h); sub(/\].*/, "", h) } else sub(/:.*/, "", h)
         print id, a[1], h }' presets/upstreams.toml > "$E/preset-endpoints"
  [ "$(wc -l < "$E/preset-endpoints")" -ge 40 ] || { echo "the preset endpoints couldn't be read"; return 1; }
  for lang in en zh-Hans; do
    if [ "$lang" = en ]; then enc=encrypted pl=plain; else enc=加密 pl=明文; fi
    for n in 1 2 3 4 5 6 7 9; do
      cfg="$E/claims-$lang-$n.toml"; out="$E/claims-$lang-$n.out"
      printf '2\n1\n%s\n\n\n\n\n\n\ny\n' "$n" | sh "$inst" --lang "$lang" --interactive --config-only "$cfg" > "$out" 2>&1 \
        || { cat "$out"; echo "$lang $n: install.sh exited non-zero"; return 1; }
      line=$(sed -n '/^2\. /,/^3\. /p' "$out" | sed -n "s/^   $n) //p" | LC_ALL=C tr 'A-Z' 'a-z')
      [ -n "$line" ] || { echo "$lang $n: the menu has no line for it"; return 1; }
      enc_n=0; plain_n=0
      for url in $(awk '/^\[\[/ { s = $0 } s == "[[upstream]]" && /^url = "/ { u = $0; sub(/^url = "/, "", u); sub(/"$/, "", u); print u }' "$cfg"); do
        sc=${url%%://*}; host=${url#*://}; host=${host%%/*}
        case "$host" in \[*) host=${host#\[}; host=${host%%]*} ;; *) host=${host%%:*} ;; esac
        case "$sc" in tls|https|h3|quic) enc_n=$((enc_n + 1)) ;; *) plain_n=$((plain_n + 1)) ;; esac
        read -r known ok < <(awk -v s="$sc" -v h="$host" '$3 == h { k[$1] = 1 } { r[NR] = $0 }
          END { for (i = 1; i <= NR; i++) { split(r[i], f, " "); if (f[1] in k) { known = 1; if (f[2] == s) ok = 1 } } print known + 0, ok + 0 }' "$E/preset-endpoints")
        if [ "$known" = 0 ]; then
          echo "$lang $n: writes $url, but $host is not in presets/upstreams.toml"; bad=1
        elif [ "$ok" = 0 ]; then
          echo "$lang $n: writes $url, but presets/upstreams.toml lists no $sc endpoint for the provider at $host"; bad=1
        fi
      done
      if [ $((enc_n + plain_n)) -eq 0 ]; then
        echo "$lang $n: wrote no upstream"; bad=1
      fi
      says_enc=no; says_pl=no
      case "$line" in *"$enc"*) says_enc=yes ;; esac
      case "$line" in *"$pl"*) says_pl=yes ;; esac
      if [ "$plain_n" -gt 0 ] && [ "$says_pl" = no ]; then
        echo "$lang $n: writes $plain_n plain upstream(s), but its menu line doesn't say plain: $line"; bad=1
      fi
      if [ "$says_pl" = yes ] && [ "$plain_n" = 0 ]; then
        echo "$lang $n: its menu line says plain, but every upstream written is encrypted: $line"; bad=1
      fi
      if [ "$says_enc" = yes ] && [ "$enc_n" = 0 ]; then
        echo "$lang $n: its menu line says encrypted, but no upstream written is: $line"; bad=1
      fi
      checked=$((checked + 1))
    done
  done
  [ "$bad" = 0 ] || return 1
  echo "checked $checked choices"
}
menu_claims_check deploy/systemd/install.sh > "$E/claims.out" 2>&1 \
  || { cat "$E/claims.out"; fail "ops_004_menu_says_what_it_writes: a menu line says something the installer doesn't write"; }
grep -qx 'checked 16 choices' "$E/claims.out" || { cat "$E/claims.out"; fail "ops_004_menu_says_what_it_writes: not every choice was checked"; }
# The check itself, on copies of install.sh that break each claim in turn, which must fail naming it:
# the menu 9 this installer once had (AliDNS over TLS, as its documentation doesn't define it), a plain
# choice that calls itself encrypted, and a mixed choice that doesn't say which part is plain.
cat > "$E/old9.txt" <<'EOF'
      9) up alibaba "tls://223.5.5.5:853" dns.alidns.com; up tencent "tls://dot.pub:853" "" 119.29.29.29; M='"alibaba", "tencent"' ;;
EOF
sed -e '/^      9) up /{' -e "r $E/old9.txt" -e d -e '}' deploy/systemd/install.sh > "$E/claims-old9.sh"
sed -e '/^msg_en() {/,/^}/s/^\(    upstream_7) printf .%s. .Cloudflare and Quad9, \)plain DNS/\1encrypted/' deploy/systemd/install.sh > "$E/claims-7enc.sh"
sed -e '/^msg_en() {/,/^}/s/(AliDNS, plain DNS)/(AliDNS)/' deploy/systemd/install.sh > "$E/claims-9noplain.sh"
sed -e 's|up tencent "tls://dot.pub:853" "" 119.29.29.29|up tencent "udp://119.29.29.29"|' deploy/systemd/install.sh > "$E/claims-9noenc.sh"
sed -e 's|up alibaba "udp://223.5.5.5"|up alibaba "tls://dns.alidns.com:853" "" 223.5.5.5|' deploy/systemd/install.sh > "$E/claims-9unknown.sh"
claim_breaks() { # copy-name expected-line: the check fails on the copy and names this claim
  cmp -s deploy/systemd/install.sh "$E/claims-$1.sh" && fail "ops_004_menu_says_what_it_writes: the test's copy '$1' is the installer itself"
  if menu_claims_check "$E/claims-$1.sh" > "$E/claims-$1.out" 2>&1; then
    cat "$E/claims-$1.out"; fail "ops_004_menu_says_what_it_writes: the copy '$1' passed the check"
  fi
  grep -qF -- "$2" "$E/claims-$1.out" || { cat "$E/claims-$1.out"; fail "ops_004_menu_says_what_it_writes: the copy '$1' didn't fail for the claim it breaks"; }
}
claim_breaks old9 "en 9: writes tls://223.5.5.5:853, but presets/upstreams.toml lists no tls endpoint for the provider at 223.5.5.5"
claim_breaks 7enc "en 7: writes 2 plain upstream(s), but its menu line doesn't say plain"
grep -qF -- "en 7: its menu line says encrypted, but no upstream written is" "$E/claims-7enc.out" \
  || { cat "$E/claims-7enc.out"; fail "ops_004_menu_says_what_it_writes: 7enc didn't fail the encrypted-without-encrypted check"; }
claim_breaks 9noplain "en 9: writes 2 plain upstream(s), but its menu line doesn't say plain"
claim_breaks 9noenc "en 9: its menu line says encrypted, but no upstream written is"
claim_breaks 9unknown "en 9: writes tls://dns.alidns.com:853, but dns.alidns.com is not in presets/upstreams.toml"
echo "ok ops_004_menu_says_what_it_writes"
f=$(run ipv6-listen '2\n\n\n\n2\n2001:db8::53\n\n\n\n3\ny\n')
grep -q 'addr = "\[2001:db8::53\]:53"' "$f" || { cat "$f"; fail "IPv6 listen address"; }
# An admin made now: the config is the same; the summary names the user.
run admin-now '2\n\n\n\n\n\n2\nalice\ncorrect-horse-battery\ncorrect-horse-battery\n\n\ny\n' >/dev/null
grep -q 'First admin: alice (created now)' "$E/admin-now.out" || { cat "$E/admin-now.out"; fail "admin summary"; }
# Wrong answers are asked again, then fall back to the default.
f=$(run retries '2\nx\n9\n\nzz\n1\n\n\n\nabc\n\n\ny\n')
grep -q 'name = "hagezi-pro"' "$f" || { cat "$f"; fail "retries"; }

# REQ: OPS-004 — a zero-padded answer is the number it spells. `[ -le ]` reads `08` as 8, but the
# answers go on as text: `08` matched no upstream and ended the install after the binary was in
# place, `030` days wrote `retention_days = 030` and `03` or `00` wrote `privacy_level = 03` (not
# valid TOML: the installed config failed `config check` and a re-run didn't ask again), and `02`
# at the first question quietly meant "the recommended settings".
# A run's answers, in order after the first (walk) one: builds, upstream [+ address], lists, listen,
# resolved, admin, days, detail, confirm. Each padded answer is a number that is NOT the default
# (02, 08, 030, 03; the default of the zero cases is 0 itself), and the run must not have asked
# again: a reply that was refused and then fell back to the default would otherwise pass for
# "read as the number".
first_time() { # run-name: no question was asked a second time
  ! grep -q 'Please type' "$E/$1.out" || { cat "$E/$1.out"; fail "ops_004_zero_padded_answers: $1: an answer was refused and asked again"; }
}
f=$(run padded-walk '02\n02\n\n\n\n\n\n\n\ny\n')                 # the walk-through, and edge builds
grep -q 'written by install.sh (guided setup)' "$f" || { cat "$f"; fail "ops_004_zero_padded_answers: 02 at the first question didn't start the walk-through"; }
grep -q 'Builds:      edge' "$E/padded-walk.out" || { cat "$E/padded-walk.out"; fail "ops_004_zero_padded_answers: 02 at the builds question isn't edge"; }
first_time padded-walk
f=$(run padded-upstream '2\n\n08\n192.168.1.1\n\n\n\n\n\n\ny\n')   # your own upstream
grep -q 'url = "udp://192.168.1.1"' "$f" && grep -q 'name = "mine"' "$f" || { cat "$f"; fail "ops_004_zero_padded_answers: 08 isn't your own upstream"; }
first_time padded-upstream
f=$(run padded-days '2\n\n\n\n\n\n\n030\n\ny\n')                  # 30 days (the default is 7)
grep -qx 'retention_days = 30' "$f" || { cat "$f"; fail "ops_004_zero_padded_answers: 030 days isn't 30"; }
first_time padded-days
f=$(run padded-privacy-3 '2\n\n\n\n\n\n\n\n03\ny\n')              # privacy level 3
grep -qx 'privacy_level = 3' "$f" || { cat "$f"; fail "ops_004_zero_padded_answers: 03 isn't privacy level 3"; }
first_time padded-privacy-3
for zeros in 00 000; do                                          # level 0 (everything): nothing is written for it
  f=$(run "padded-privacy-$zeros" "2\n\n\n\n\n\n\n\n$zeros\ny\n")
  { grep -q 'written by install.sh (guided setup)' "$f" && ! grep -q 'privacy_level' "$f"; } \
    || { cat "$f"; fail "ops_004_zero_padded_answers: $zeros isn't privacy level 0"; }
  first_time "padded-privacy-$zeros"                             # 0 is the default too: only "no second asking" shows it was read
done
echo "ok ops_004_zero_padded_answers_are_the_number_they_spell"

# "No" at the summary installs nothing.
printf '2\n\n\n\n\n\n\n\n\nn\n' | sh deploy/systemd/install.sh --interactive --config-only "$E/no.toml" > "$E/no.out" 2>&1
[ -f "$E/no.toml" ] && fail "a config was written after 'no'"
grep -q 'Nothing was installed' "$E/no.out" || fail "no 'Nothing was installed'"

# REQ: OPS-004 — the installer's language: --lang zh-Hans (or WAYLINE_LANG) gives the Simplified
# Chinese catalog (prompts, summary, and the config's own comments); the locale alone doesn't (below);
# a tag with no catalog yet is a placeholder and prints English.
i18n_keys() { # file en|zh_hans
  sed -n '/^# BEGIN i18n/,/^# END i18n/p' "$1" \
    | sed -n "/^msg_$2() {/,/^}/p" \
    | sed -n 's/^    \([a-z0-9_]*\)).*/\1/p' | LC_ALL=C sort
}
# English is the source text: a Chinese message missing for an English key is reported, never failed
# (the installer shows English for it, one key at a time), so an English message can be added or
# changed without a reader of Chinese. A Chinese key that English doesn't have fails: it is never
# shown (a misspelled or left-over key). The web UI's rule for its language packs (ADR-189).
i18n_check() { # file
  local missing extra
  i18n_keys "$1" en > "$E/i18n.en"
  i18n_keys "$1" zh_hans > "$E/i18n.zh"
  [ -s "$E/i18n.en" ] || { echo "the i18n catalog keys couldn't be read (the block or its cases moved)"; return 1; }
  missing=$(LC_ALL=C comm -23 "$E/i18n.en" "$E/i18n.zh" | tr '\n' ' ')
  extra=$(LC_ALL=C comm -13 "$E/i18n.en" "$E/i18n.zh" | tr '\n' ' ')
  if [ -n "$missing" ]; then
    echo "note: zh-Hans has no translation yet for (shown in English): $missing"
    [ -z "${GITHUB_ACTIONS:-}" ] || echo "::notice title=install.sh zh-Hans::no translation yet for (shown in English): $missing"
  fi
  if [ -n "$extra" ]; then
    echo "zh-Hans has keys that English doesn't have (never shown): $extra"
    return 1
  fi
}
i18n_check deploy/systemd/install.sh > "$E/i18n.out" 2>&1 || { cat "$E/i18n.out"; fail "the installer's catalogs: a zh-Hans key that English doesn't have"; }
cat "$E/i18n.out"
# REQ: OPS-004 — on copies of install.sh: without one Chinese message the check passes and names it,
# and the installer shows that message in English and the others in Chinese; a Chinese key that
# English doesn't have fails the check.
sed -e '/^msg_zh_hans() {/,/^}/{' -e '/^    welcome)/d' -e '}' deploy/systemd/install.sh > "$E/zh-missing.sh"
[ "$(i18n_keys "$E/zh-missing.sh" zh_hans | wc -l)" -lt "$(i18n_keys deploy/systemd/install.sh zh_hans | wc -l)" ] \
  || fail "ops_004_missing_translation_is_reported_not_failed: the test's copy still has the Chinese welcome"
i18n_check "$E/zh-missing.sh" > "$E/zh-missing.out" 2>&1 \
  || { cat "$E/zh-missing.out"; fail "ops_004_missing_translation_is_reported_not_failed: a missing Chinese message failed the check"; }
grep -qw 'welcome' "$E/zh-missing.out" || { cat "$E/zh-missing.out"; fail "ops_004_missing_translation_is_reported_not_failed: the missing message isn't reported"; }
printf '2\n\n\n\n\n\n\n\n\nn\n' | sh "$E/zh-missing.sh" --lang zh-Hans --interactive --config-only "$E/zh-missing.toml" > "$E/zh-missing.run" 2>&1 \
  || { cat "$E/zh-missing.run"; fail "ops_004_missing_translation_is_reported_not_failed: the copy exited non-zero"; }
{ grep -qF 'Welcome to Wayline.' "$E/zh-missing.run" && grep -qF '逐项引导我选择' "$E/zh-missing.run"; } \
  || { cat "$E/zh-missing.run"; fail "ops_004_missing_translation_is_reported_not_failed: not English for the missing message and Chinese for the others"; }
sed -e '/^msg_zh_hans() {/,/^}/s/^    welcome)/    welcome_extra) printf x ;;\n    welcome)/' deploy/systemd/install.sh > "$E/zh-extra.sh"
grep -q '^    welcome_extra)' "$E/zh-extra.sh" || fail "ops_004_missing_translation_is_reported_not_failed: the test's copy has no extra key"
if i18n_check "$E/zh-extra.sh" > "$E/zh-extra.out" 2>&1; then
  cat "$E/zh-extra.out"; fail "ops_004_missing_translation_is_reported_not_failed: a Chinese key that English doesn't have passed the check"
fi
grep -qw 'welcome_extra' "$E/zh-extra.out" || { cat "$E/zh-extra.out"; fail "ops_004_missing_translation_is_reported_not_failed: the extra key isn't named"; }
echo "ok ops_004_missing_translation_is_reported_not_failed"
printf '2\n\n\n\n\n\n\n\n\n\ny\n' | sh deploy/systemd/install.sh --lang zh-Hans --interactive --config-only "$E/zh.toml" > "$E/zh.out" 2>&1 \
  || { cat "$E/zh.out"; fail "zh-Hans: install.sh exited non-zero"; }
[ -f "$E/zh.toml" ] || { cat "$E/zh.out"; fail "zh-Hans: no config written"; }
"$B" config check "$E/zh.toml" > "$E/zh.check" 2>&1 || { cat "$E/zh.toml" "$E/zh.check"; fail "zh-Hans: config check"; }
grep -q '欢迎使用 Wayline' "$E/zh.out" || { cat "$E/zh.out"; fail "zh-Hans: no Chinese welcome"; }
grep -q '第一个管理员' "$E/zh.out" || { cat "$E/zh.out"; fail "zh-Hans: no Chinese summary"; }
grep -q '由 install.sh（引导式设置）生成' "$E/zh.toml" || { cat "$E/zh.toml"; fail "zh-Hans: the config comments aren't Chinese"; }
# The tag is case-insensitive (BCP 47), and WAYLINE_LANG alone selects the language too.
printf '\n' | sh deploy/systemd/install.sh --lang zh-hans --interactive --config-only "$E/lower-zh.toml" > "$E/lower-zh.out" 2>&1 \
  || { cat "$E/lower-zh.out"; fail "zh-hans: install.sh exited non-zero"; }
grep -q '欢迎使用 Wayline' "$E/lower-zh.out" || { cat "$E/lower-zh.out"; fail "zh-hans: not Chinese"; }
printf '\n' | WAYLINE_LANG=zh-Hans sh deploy/systemd/install.sh --interactive --config-only "$E/env-zh.toml" > "$E/env-zh.out" 2>&1 \
  || { cat "$E/env-zh.out"; fail "WAYLINE_LANG: install.sh exited non-zero"; }
grep -q '欢迎使用 Wayline' "$E/env-zh.out" || { cat "$E/env-zh.out"; fail "WAYLINE_LANG: not Chinese"; }
# A placeholder language falls back to English, and an explicit --lang beats the environment.
printf '\n' | WAYLINE_LANG=zh-Hans sh deploy/systemd/install.sh --lang ja --interactive --config-only "$E/placeholder.toml" > "$E/placeholder.out" 2>&1 \
  || { cat "$E/placeholder.out"; fail "placeholder language: install.sh exited non-zero"; }
grep -q 'Welcome to Wayline' "$E/placeholder.out" || { cat "$E/placeholder.out"; fail "placeholder language: not English"; }
if grep -q '欢迎' "$E/placeholder.out"; then cat "$E/placeholder.out"; fail "placeholder language: showed Chinese"; fi
# --help follows the language, and an option-like value is refused rather than taken as a tag.
sh deploy/systemd/install.sh --lang zh-Hans --help > "$E/help-zh.out" 2>&1 \
  || { cat "$E/help-zh.out"; fail "zh-Hans --help: exited non-zero"; }
grep -q '用法：sudo sh install.sh' "$E/help-zh.out" || { cat "$E/help-zh.out"; fail "zh-Hans --help: not Chinese"; }
if sh deploy/systemd/install.sh --lang --help > "$E/lang-bad.out" 2>&1; then
  cat "$E/lang-bad.out"; fail "--lang took --help as a language tag"
fi
grep -q 'unknown language --help' "$E/lang-bad.out" || { cat "$E/lang-bad.out"; fail "--lang --help: not refused as a language"; }
# REQ: OPS-004 (ADR-214) — the web UI offers zh-Hans, so LOCALE_LANGS lists it and a locale that means
# Simplified Chinese picks it by itself, --help too. --lang en and WAYLINE_LANG=en still force English
# (--lang wins over the locale), and every other locale keeps English: Traditional Chinese (a Simplified
# catalog is not given to a reader of Traditional), English, C. With LOCALE_LANGS emptied in a copy, no
# locale picks a language: the list is the rule.
NOLOC='env -u WAYLINE_LANG -u LC_ALL -u LC_MESSAGES -u LANG'
for loc in LANG=zh_CN.UTF-8 LC_ALL=zh_CN.UTF-8 LC_MESSAGES=zh_SG.UTF-8 LANG=zh_Hans LANG=zh; do
  printf '\n' | $NOLOC "$loc" sh deploy/systemd/install.sh --interactive --config-only "$E/loc.toml" > "$E/loc.out" 2>&1 \
    || { cat "$E/loc.out"; fail "ops_004_locale_picks_a_language_the_web_ui_offers: $loc: install.sh exited non-zero"; }
  grep -q '欢迎使用 Wayline' "$E/loc.out" \
    || { cat "$E/loc.out"; fail "ops_004_locale_picks_a_language_the_web_ui_offers: $loc didn't pick Chinese"; }
  $NOLOC "$loc" sh deploy/systemd/install.sh --help > "$E/loc-help.out" 2>&1 \
    || { cat "$E/loc-help.out"; fail "ops_004_locale_picks_a_language_the_web_ui_offers: $loc: --help exited non-zero"; }
  grep -q '用法：sudo sh install.sh' "$E/loc-help.out" \
    || { cat "$E/loc-help.out"; fail "ops_004_locale_picks_a_language_the_web_ui_offers: $loc: --help isn't Chinese"; }
  # English on request: --lang en, and WAYLINE_LANG=en.
  printf '\n' | $NOLOC "$loc" sh deploy/systemd/install.sh --lang en --interactive --config-only "$E/loc-en.toml" > "$E/loc-en.out" 2>&1 \
    || { cat "$E/loc-en.out"; fail "ops_004_locale_picks_a_language_the_web_ui_offers: $loc --lang en: install.sh exited non-zero"; }
  { grep -qF 'Welcome to Wayline.' "$E/loc-en.out" && ! grep -q '欢迎' "$E/loc-en.out"; } \
    || { cat "$E/loc-en.out"; fail "ops_004_locale_picks_a_language_the_web_ui_offers: $loc --lang en wasn't English"; }
  printf '\n' | $NOLOC "$loc" WAYLINE_LANG=en sh deploy/systemd/install.sh --interactive --config-only "$E/loc-en.toml" > "$E/loc-en.out" 2>&1 \
    || { cat "$E/loc-en.out"; fail "ops_004_locale_picks_a_language_the_web_ui_offers: $loc WAYLINE_LANG=en: install.sh exited non-zero"; }
  { grep -qF 'Welcome to Wayline.' "$E/loc-en.out" && ! grep -q '欢迎' "$E/loc-en.out"; } \
    || { cat "$E/loc-en.out"; fail "ops_004_locale_picks_a_language_the_web_ui_offers: $loc WAYLINE_LANG=en wasn't English"; }
done
for loc in LANG=zh_TW.UTF-8 LANG=zh_HK.UTF-8 LANG=en_US.UTF-8 LANG=C LANG=de_DE.UTF-8; do
  printf '\n' | $NOLOC "$loc" sh deploy/systemd/install.sh --interactive --config-only "$E/loc.toml" > "$E/loc.out" 2>&1 \
    || { cat "$E/loc.out"; fail "ops_004_locale_picks_a_language_the_web_ui_offers: $loc: install.sh exited non-zero"; }
  { grep -qF 'Welcome to Wayline.' "$E/loc.out" && ! grep -q '欢迎' "$E/loc.out"; } \
    || { cat "$E/loc.out"; fail "ops_004_locale_picks_a_language_the_web_ui_offers: $loc chose Chinese"; }
  $NOLOC "$loc" sh deploy/systemd/install.sh --help > "$E/loc-help.out" 2>&1 \
    || { cat "$E/loc-help.out"; fail "ops_004_locale_picks_a_language_the_web_ui_offers: $loc: --help exited non-zero"; }
  { grep -q '^# Options:' "$E/loc-help.out" && ! grep -q '用法' "$E/loc-help.out"; } \
    || { cat "$E/loc-help.out"; fail "ops_004_locale_picks_a_language_the_web_ui_offers: $loc: --help isn't English"; }
done
sed 's/^LOCALE_LANGS=.*/LOCALE_LANGS=/' deploy/systemd/install.sh > "$E/locale-off.sh"
grep -qx 'LOCALE_LANGS=' "$E/locale-off.sh" || fail "ops_004_locale_picks_a_language_the_web_ui_offers: install.sh has no LOCALE_LANGS= line"
$NOLOC LANG=zh_CN.UTF-8 sh "$E/locale-off.sh" --help > "$E/locale-off.out" 2>&1 || true
grep -q '^# Options:' "$E/locale-off.out" || { cat "$E/locale-off.out"; fail "ops_004_locale_picks_a_language_the_web_ui_offers: with LOCALE_LANGS empty a zh_CN locale picked a language"; }
echo "ok ops_004_locale_picks_a_language_the_web_ui_offers"
# REQ: OPS-004 (ADR-214) — one rule decides when the locale picks a language: LOCALE_LANGS in install.sh
# lists exactly the languages the web UI offers ("offered": true in ui/src/locales/manifest.json) that
# the installer has a catalog for. Checked on the files, and on copies where only one side offers
# zh-Hans, which must fail.
locale_langs_check() { # install.sh manifest.json
  local offered want='' have t
  offered=$(python3 -c 'import json, sys
m = json.load(open(sys.argv[1], encoding="utf-8"))
print(" ".join(sorted(t for t, v in m.items() if isinstance(v, dict) and v.get("offered") is True)))' "$2") \
    || { echo "the manifest $2 couldn't be read"; return 1; }
  for t in $offered; do
    if grep -q "^msg_$(printf '%s' "$t" | tr 'ABCDEFGHIJKLMNOPQRSTUVWXYZ-' 'abcdefghijklmnopqrstuvwxyz_')() {" "$1"; then want="$want $t"; fi
  done
  have=$(sed -n 's/^LOCALE_LANGS=//p' "$1" | tr -d "\"'")
  [ "$(printf '%s\n' $want | LC_ALL=C sort)" = "$(printf '%s\n' $have | LC_ALL=C sort)" ] \
    || { echo "LOCALE_LANGS is '$have'; offered by the web UI, with an installer catalog: '${want# }'"; return 1; }
}
locale_langs_check deploy/systemd/install.sh ui/src/locales/manifest.json > "$E/locale-langs.out" 2>&1 \
  || { cat "$E/locale-langs.out"; fail "ops_004_locale_langs_follow_the_web_ui: install.sh and the web UI disagree on the languages the locale picks"; }
sed 's/^LOCALE_LANGS=.*/LOCALE_LANGS=/' deploy/systemd/install.sh > "$E/ll-off.sh"
sed 's/^LOCALE_LANGS=.*/LOCALE_LANGS=zh-Hans/' deploy/systemd/install.sh > "$E/ll-on.sh"
for o in none zh; do
  python3 -c 'import json, sys
m = json.load(open(sys.argv[1], encoding="utf-8"))
for t, v in m.items():
    if isinstance(v, dict): v["offered"] = (sys.argv[2] == "zh" and t == "zh-Hans")
print(json.dumps(m))' ui/src/locales/manifest.json "$o" > "$E/manifest-$o.json"
done
for c in 'off none pass' 'on zh pass' 'off zh fail' 'on none fail'; do
  read -r ll mo want <<<"$c"
  if locale_langs_check "$E/ll-$ll.sh" "$E/manifest-$mo.json" > "$E/ll.out" 2>&1; then r=pass; else r=fail; fi
  [ "$r" = "$want" ] || { cat "$E/ll.out"; fail "ops_004_locale_langs_follow_the_web_ui: LOCALE_LANGS $ll, the web UI offering $mo: $r, expected $want"; }
done
echo "ok ops_004_locale_langs_follow_the_web_ui"
# REQ: OPS-004 — the two --help texts are written by hand: every option the English one lists (an
# option's own line) the Chinese one lists too, and the other way round, and both name the same
# WAYLINE_ variables; the options listed are the ones the argument loop takes (less --help). Checked
# on install.sh, and on a copy whose Chinese text lacks an option's line, which must fail.
help_names() { # install.sh tag: the options its --help lists and the WAYLINE_ variables it names
  local out
  out=$(sh "$1" --lang "$2" --help 2>&1)
  { printf '%s\n' "$out" | sed -nE 's/^(#   |  )(--[a-z][a-z-]*[a-z])( .*)?$/\2/p'
    printf '%s\n' "$out" | grep -oE 'WAYLINE_[A-Z_]*[A-Z]'; } | LC_ALL=C sort -u
}
help_match() { # install.sh: "<" names only the English --help has, ">" only the Chinese one
  diff <(help_names "$1" en) <(help_names "$1" zh-Hans)
}
parser_options() { # install.sh: the --options its argument loop takes, less --help
  sed -n '/^while \[ \$# -gt 0 \]; do$/,/^done$/p' "$1" | sed -nE 's/^    (-[-a-z|]*)\).*/\1/p' \
    | tr '|' '\n' | grep -E '^--' | grep -vx -- '--help' | LC_ALL=C sort -u
}
help_match deploy/systemd/install.sh > "$E/help-names.out" 2>&1 \
  || { cat "$E/help-names.out"; fail "ops_004_help_options_match: the English and Chinese --help name different options (<: English only, >: Chinese only)"; }
diff <(help_names deploy/systemd/install.sh en | grep -E '^--') <(parser_options deploy/systemd/install.sh) > "$E/help-parser.out" 2>&1 \
  || { cat "$E/help-parser.out"; fail "ops_004_help_options_match: the English --help and the argument loop have different options (<: --help only, >: the loop only)"; }
[ "$(parser_options deploy/systemd/install.sh | wc -l)" -ge 12 ] \
  || { parser_options deploy/systemd/install.sh; fail "ops_004_help_options_match: the argument loop's options couldn't be read"; }
[ "$(help_names deploy/systemd/install.sh en | wc -l)" -ge 15 ] \
  || { help_names deploy/systemd/install.sh en; fail "ops_004_help_options_match: the English --help names too few options to compare"; }
# (--stable is still named in the text of --cluster-updates: only its own line is gone.)
sed -e '/^usage_zh_hans() {/,/^}/{' -e '/^  --stable /d' -e '}' deploy/systemd/install.sh > "$E/help-missing.sh"
if help_match "$E/help-missing.sh" > "$E/help-missing.out" 2>&1; then
  fail "ops_004_help_options_match: a copy whose Chinese --help lacks the --stable line passed"
fi
grep -q -- '< --stable' "$E/help-missing.out" || { cat "$E/help-missing.out"; fail "ops_004_help_options_match: the option the Chinese --help lacks isn't named"; }
echo "ok ops_004_help_options_match"
# REQ: OPS-004 — a yes/no answer means what it says. In Chinese, 是, 是的, 好, 对 and the full-width
# ｙ/Ｙ are yes; 否, 不, 不要 and the full-width ｎ/Ｎ are no; anything else is asked again (three
# tries, then the default). English keeps its rule. Checked on the two questions that change the
# machine's resolver, cut out of install.sh with the catalogs: uninstall's "restore systemd-resolved?"
# (yes_no, default y) and the [Y/n] question about the stub listener (stub_answer); and end to end
# at the walk-through's step 5 and its last question.
sed -n '/^# BEGIN i18n/,/^# END i18n/p' deploy/systemd/install.sh > "$E/yn-i18n.sh"
sed -n '/^# BEGIN yes-no/,/^# END yes-no/p' deploy/systemd/install.sh > "$E/yn.sh"
grep -q '^stub_answer()' "$E/yn.sh" || fail "ops_004_yes_no_answers_mean_what_they_say: install.sh has no yes-no block with stub_answer"
yn() { # lang question answers: what the question prints, then =yes or =no on a line of its own
  printf '%b' "$3" | UI_LANG="$1" sh -c 'set -eu; . "$1"; . "$2"
    case "$3" in
      restore) if yes_no ask_restore_resolver y; then printf "\n=yes\n"; else printf "\n=no\n"; fi ;;
      stub) msgf ask_disable_stub; stub_answer; printf "\n=%s\n" "$DISABLE_STUB" ;;
    esac' sh "$E/yn-i18n.sh" "$E/yn.sh" "$2" 2>&1
}
yn_is() { # lang question answers expected [times asked again]
  local out got again
  out=$(yn "$1" "$2" "$3") || { printf '%s\n' "$out"; fail "ops_004_yes_no_answers_mean_what_they_say: $1 $2 '$3' exited non-zero"; }
  got=$(printf '%s\n' "$out" | sed -n 's/^=//p')
  again=$(printf '%s\n' "$out" | grep -c -e 'Please answer y or n' -e '请输入 y（是）或 n（否）' || true)
  { [ "$got" = "$4" ] && [ "$again" = "${5:-0}" ]; } \
    || { printf '%s\n' "$out"; fail "ops_004_yes_no_answers_mean_what_they_say: $1 $2 '$3' gave '$got', asked again $again times; expected $4, ${5:-0}"; }
}
# English: as before, never asked again (y or yes is yes at the restore question, n or no is no at
# the [Y/n] one, whatever else is typed).
for a in 'y' 'yes' ''; do yn_is en restore "$a\n" yes; done
for a in 'n' 'x' '是'; do yn_is en restore "$a\n" no; done
for a in '' 'y' 'x' '否'; do yn_is en stub "$a\n" yes; done
for a in 'n' 'no'; do yn_is en stub "$a\n" no; done
# Chinese, both questions.
for q in restore stub; do
  for a in '是' '是的' '好' '对' 'ｙ' 'Ｙ' 'y' 'yes' ''; do yn_is zh-Hans "$q" "$a\n" yes; done
  for a in '否' '不' '不要' 'ｎ' 'Ｎ' 'n' 'No'; do yn_is zh-Hans "$q" "$a\n" no; done
  yn_is zh-Hans "$q" 'x\n否\n' no 1
  yn_is zh-Hans "$q" 'x\nx\nx\n' yes 2
done
# End to end in Chinese: 否 at step 5 leaves systemd-resolved as it is, 是 at the last question writes
# the config; 是 at step 5 turns the stub off.
printf '2\n\n\n\n\n否\n\n\n\n是\n' | sh deploy/systemd/install.sh --lang zh-Hans --interactive --config-only "$E/yn-walk-no.toml" > "$E/yn-walk-no.out" 2>&1 \
  || { cat "$E/yn-walk-no.out"; fail "ops_004_yes_no_answers_mean_what_they_say: walk-through: exited non-zero"; }
{ [ -f "$E/yn-walk-no.toml" ] && grep -q 'resolved：  保持原样' "$E/yn-walk-no.out"; } \
  || { cat "$E/yn-walk-no.out"; fail "ops_004_yes_no_answers_mean_what_they_say: walk-through: 否 at step 5 or 是 at the last question read the wrong way"; }
printf '2\n\n\n\n\n是\n\n\n\n是\n' | sh deploy/systemd/install.sh --lang zh-Hans --interactive --config-only "$E/yn-walk-yes.toml" > "$E/yn-walk-yes.out" 2>&1 \
  || { cat "$E/yn-walk-yes.out"; fail "ops_004_yes_no_answers_mean_what_they_say: walk-through: exited non-zero"; }
{ [ -f "$E/yn-walk-yes.toml" ] && grep -q 'resolved：  若它占用 53 端口' "$E/yn-walk-yes.out"; } \
  || { cat "$E/yn-walk-yes.out"; fail "ops_004_yes_no_answers_mean_what_they_say: walk-through: 是 at step 5 read the wrong way"; }
echo "ok ops_004_yes_no_answers_mean_what_they_say"
# REQ: OPS-004 — WAYLINE_LANG is the installer's: it is read, then left out of the environment of
# everything the installer runs (the binary would warn about an unknown WAYLINE_ variable). A fake
# `hostname`, which the walk-through runs for "one address only", records what it gets.
mkdir -p "$E/envbin"
printf '#!/bin/sh\nenv > "%s/hostname.env"\necho 192.0.2.9\n' "$E" > "$E/envbin/hostname"
chmod +x "$E/envbin/hostname"
printf '2\n\n\n\n2\n\n\n\n\n\nn\n' | PATH="$E/envbin:$PATH" WAYLINE_LANG=zh-Hans sh deploy/systemd/install.sh --interactive --config-only "$E/env.toml" > "$E/env.out" 2>&1 \
  || { cat "$E/env.out"; fail "ops_004_wayline_lang_is_not_passed_on: install.sh exited non-zero"; }
grep -q '欢迎使用 Wayline' "$E/env.out" || { cat "$E/env.out"; fail "ops_004_wayline_lang_is_not_passed_on: WAYLINE_LANG=zh-Hans wasn't read"; }
[ -f "$E/hostname.env" ] || { cat "$E/env.out"; fail "ops_004_wayline_lang_is_not_passed_on: the fake hostname wasn't run"; }
! grep -q '^WAYLINE_LANG=' "$E/hostname.env" || fail "ops_004_wayline_lang_is_not_passed_on: a program the installer ran got $(grep '^WAYLINE_LANG=' "$E/hostname.env")"
echo "ok ops_004_wayline_lang_is_not_passed_on"
# REQ: OPS-004 — --help is in the language of the last valid --lang on the command line, before or
# after --help (else WAYLINE_LANG's); an invalid tag after --help is ignored, and anything else
# after it is not read, as before.
help_is() { # en|zh WAYLINE_LANG args...
  local want=$1 env=$2 out
  shift 2
  out=$(WAYLINE_LANG="$env" sh deploy/systemd/install.sh "$@" 2>&1) \
    || { printf '%s\n' "$out"; fail "ops_004_help_follows_lang_in_any_order: $* exited non-zero"; }
  case "$want" in
    zh) printf '%s\n' "$out" | grep -q '^用法：sudo sh install.sh' ;;
    en) printf '%s\n' "$out" | grep -q '^# Options:' && ! printf '%s\n' "$out" | grep -q '用法' ;;
  esac || { printf '%s\n' "$out" | head -n 3; fail "ops_004_help_follows_lang_in_any_order: WAYLINE_LANG=$env $* isn't the $want help"; }
}
help_is zh en --help --lang zh-Hans
help_is zh en --lang zh-Hans --help
help_is zh en -h --lang ZH-HANS
help_is en en --help --lang zh-Hans --lang en
help_is en en --lang zh-Hans --help --lang en
help_is en en --help
help_is en en --help --lang -x
help_is en en --help --bogus
help_is zh zh-Hans --help
help_is en zh-Hans --help --lang en
echo "ok ops_004_help_follows_lang_in_any_order"

# Without a terminal (piped or automated) nothing is asked: the starter config.
sh deploy/systemd/install.sh --config-only "$E/piped.toml" < /dev/null > "$E/piped.out" 2>&1
grep -q 'Which' "$E/piped.out" && fail "asked a question without a terminal"
cmp -s "$E/piped.toml" deploy/compose/wayline.toml || fail "the piped install's config isn't the starter"
printf '2\n' | sh deploy/systemd/install.sh --yes --config-only "$E/yes.toml" > "$E/yes.out" 2>&1
grep -q 'Which' "$E/yes.out" && fail "--yes asked a question"

# REQ: OPS-004 — the installer's wait for port 53 (after it turns the resolver's stub off, before it
# starts the service) and its single start, against a fake `ss`; nothing on this machine changes.
bash deploy/systemd/portwait-test.sh "$B" > "$E/portwait.out" 2>&1 || { cat "$E/portwait.out"; fail "portwait-test.sh"; }
cat "$E/portwait.out"
echo "PASS ($(find "$E" -name '*.check' | wc -l) configs checked)"
