#!/bin/sh
# Wayline native installer (REQ: OPS-004, spec/08 §4, ADR-038).
#
#   curl -fsSLO https://raw.githubusercontent.com/miguellzzz72-source/wayline/main/deploy/systemd/install.sh
#   less install.sh                 # read it first
#   sudo sh install.sh              # latest release;  --edge for builds from main
#
# Downloads the static binary for this machine, verifies the release signature (minisign)
# and the binary's SHA-256, creates the `wayline` system user, installs a hardened systemd
# unit and a starter config (an existing config is never overwritten), and starts the
# service. Re-running it upgrades the binary (or use `wayline self-update`).
#
# In a terminal, a new install first asks: the recommended settings (press Enter), or a walk
# through the options (builds, upstreams, blocklists, the listen address, systemd-resolved, the
# first admin, the query log), each with its default (Enter or `skip` keeps it).
#
# Options:
#   --edge                   follow builds from main instead of tagged releases
#   --stable                 follow tagged releases (the default). With --cluster-updates on a node
#                            that runs an edge build, one of --edge or --stable must be given.
#   --yes                    skip the guided questions: the recommended settings. (In a terminal,
#                            the one about systemd-resolved's stub listener is still asked,
#                            unless --disable-resolved-stub answers it.)
#   --interactive            ask even without a terminal, reading answers from stdin
#   --lang TAG               the language of the questions and messages: en or zh-Hans (Simplified
#                            Chinese, case-insensitive). Without --lang or WAYLINE_LANG, a
#                            Simplified Chinese locale (LANG or LC_ALL: zh_CN, zh_SG, zh_Hans)
#                            picks zh-Hans and any other locale English; --lang en (or
#                            WAYLINE_LANG=en) forces English. Other tags are placeholders for now
#                            and print English.
#   --config-only FILE       ask, write the config to FILE, and stop (no root needed)
#   --disable-resolved-stub  turn off systemd-resolved's stub listener on 127.0.0.53:53
#                            (needed when it holds port 53; asked interactively otherwise).
#                            The install then waits (up to 15 s) for port 53 to be free before
#                            it starts the service, and says what holds it if it isn't.
#   --no-start               install but don't enable or start the service
#   --cluster-updates        let the cluster install newer versions on this node: enables
#                            wayline-update.path (REQ: OPS-014). Off by default; re-runs keep
#                            whatever it is. `wayline ctl upgrade` and the Helm chart's
#                            upgradeHook use it. The units are written for the config's
#                            [node] data_dir (they watch <data_dir>/update/ only), its [api]
#                            address (the health check after an update), and the update channel
#                            (--edge: edge, else the installed version's). Refused when the
#                            binary's folder isn't root's alone, the data directory is under
#                            /home or /root or in a folder that isn't root's, the API is off, or
#                            the node doesn't answer at its [api] address; and on a node that
#                            runs an edge build unless --edge (stay on edge) or --stable is given.
#   --uninstall              stop and remove the service, its unit, and the binary; offers to
#                            restore systemd-resolved if the install changed it, and keeps
#                            /etc/wayline and /var/lib/wayline unless you say otherwise
#   --purge                  with --uninstall: also delete the config, the data, and the user
#   --keep-resolver          with --uninstall: leave systemd-resolved as the install set it
# Environment (mirrors, language, and tests): WAYLINE_RELEASE_URL (base URL of the release files),
# WAYLINE_RELEASE_PUBKEY (minisign public key), WAYLINE_PREFIX (default /usr/local),
# WAYLINE_LANG (the same as --lang), WAYLINE_PORT_WAIT (seconds to wait for port 53 after
# turning the stub listener off; default 15).
set -eu

REPO_RAW="https://raw.githubusercontent.com/miguellzzz72-source/wayline/main"
# Run from a checkout (or the tests), the unit and starter config come from next to this script.
HERE="$(cd "$(dirname "$0")" && pwd)"
PUBKEY_DEFAULT="RWQSVukPYI4mZximvuqnLSiH56cyTwz6uEWQEFyWDhqvpBHC8DdyYK5T"
PUBKEY="${WAYLINE_RELEASE_PUBKEY:-$PUBKEY_DEFAULT}"
PREFIX="${WAYLINE_PREFIX:-/usr/local}"
CHANNEL=stable
CHANNEL_FLAG=
DISABLE_STUB=ask
START=yes
INTERACTIVE=auto
CONFIG_ONLY=
UNINSTALL=no
PURGE=ask
RESTORE_RESOLVER=ask
WAIT_PORT53=no
CLUSTER_UPDATES=no

say() { printf '\033[1m==>\033[0m %s\n' "$*"; }
die() { printf 'error: %s\n' "$*" >&2; exit 1; }

# REQ: OPS-004, DOC-001 — the installer's own language. English is the source text and the
# fallback; a catalog translates one key at a time, so a language with no catalog (every tag but
# zh-Hans today: the others are placeholders) still prints English. Catalogs print without a
# trailing newline: msg() adds one, msgf() does not (a prompt continues on the same line).
# Add a language: write msg_<tag>() beside msg_zh_hans() and name it in msg(). The tag is the
# web UI's (ADR-189): zh-Hans, not zh_CN. A key a catalog lacks prints English and is reported by
# deploy/systemd/guided-e2e.sh, never failed; a key English lacks fails there (ADR-214).
ui_lang_key() { printf '%s' "$1" | tr '[:upper:]' '[:lower:]'; }
ui_lang_tag() { # tag → en, zh-Hans, or the tag itself (a placeholder, English for now)
  _ui_tag="$(ui_lang_key "$1")"
  case "$_ui_tag" in
    en|en_*|en-*|en.*|c|posix) printf '%s\n' en ;;
    zh|zh_cn*|zh-cn*|zh_sg*|zh-sg*|zh_hans*|zh-hans*) printf '%s\n' zh-Hans ;;
    *) printf '%s\n' "$1" ;;
  esac
}
ui_lang_valid() { # a --lang value: letters, digits, `.`, `_` and `-`, not first (spelled out, not ranges)
  case "$1" in ''|-*|*[!abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789._-]*) return 1 ;; esac
}
ui_lang_locale() { # the process locale's language: one this installer has, else English
  _ui_locale="$(ui_lang_key "${LC_ALL:-${LC_MESSAGES:-${LANG:-}}}")"
  case "$_ui_locale" in
    zh|zh_cn*|zh-cn*|zh_sg*|zh-sg*|zh_hans*|zh-hans*) printf '%s\n' zh-Hans ;;
    *) printf '%s\n' en ;;
  esac
}
# REQ: OPS-004 (ADR-214) — the language is chosen with --lang or WAYLINE_LANG; the locale picks only
# a language listed here, and one is listed once the web UI offers it (ui/src/locales/manifest.json;
# the web UI offers zh-Hans, and the installer has a catalog for it).
LOCALE_LANGS=zh-Hans
if [ -n "${WAYLINE_LANG:-}" ]; then UI_LANG="$(ui_lang_tag "$WAYLINE_LANG")"
else
  UI_LANG="$(ui_lang_locale)"
  case " $LOCALE_LANGS " in *" $UI_LANG "*) ;; *) UI_LANG=en ;; esac
fi
# WAYLINE_LANG is the installer's own: nothing it runs gets it (the binary warns about a WAYLINE_
# variable it doesn't know).
unset WAYLINE_LANG

# BEGIN i18n — deploy/systemd/portwait-test.sh and update-units-test.sh cut this block out and
# set UI_LANG=en before sourcing it, so keep it free of the script's other functions and variables.
msg_en() {
  case "$1" in
    err_config_only_file) printf '%s' '--config-only needs a file' ;;
    err_lang_missing) printf '%s' '--lang needs a language tag' ;;
    err_unknown_option) printf 'unknown option %s (see --help)' "$2" ;;
    err_lang) printf 'unknown language %s (supported: en, zh-Hans; other tags are placeholders and print English)' "$2" ;;
    err_root) printf '%s' 'run as root (sudo sh install.sh)' ;;
    err_linux) printf '%s' 'Linux only' ;;
    err_systemd) printf '%s' 'systemd is required (or use the container image)' ;;
    err_root_uninstall) printf '%s' 'run as root (sudo sh install.sh --uninstall)' ;;

    ask_default_suffix) printf ' [%s]: ' "$2" ;;
    prompt_yes_no) printf '%s' ' (y/n)' ;;
    retry_number_zero) printf '  Please type a number from 0 to %s.' "$2" ;;
    retry_number) printf '  Please type a number from 1 to %s.' "$2" ;;
    retry_yes_no) printf '%s' '  Please answer y or n.' ;;

    uninstall_resolver_intro) printf "The install turned off systemd-resolved's stub listener so Wayline could use port 53,\nand pointed this machine's own lookups at Wayline. Without Wayline, they'd go nowhere." ;;
    ask_restore_resolver) printf "Restore systemd-resolved as this machine's resolver?" ;;
    ask_purge) printf 'Also delete the configuration and data (/etc/wayline, /var/lib/wayline: users, query log, lists)?' ;;
    say_stopping) printf '%s' 'Stopping and removing the wayline service' ;;
    say_removed_binary) printf 'Removed %s' "$2" ;;
    say_left_resolver) printf 'Left systemd-resolved as the install set it: %s still points lookups at 127.0.0.1' "$2" ;;
    say_deleted) printf '%s' 'Deleted /etc/wayline, /var/lib/wayline, and the wayline user' ;;
    say_kept) printf '%s' 'Kept /etc/wayline and /var/lib/wayline (a later install picks them up; --purge deletes them)' ;;
    say_uninstalled) printf "%s" "Wayline is uninstalled. Point your router's DNS setting back at your previous server if it used this machine." ;;
    say_restored_resolver) printf 'Restored systemd-resolved: this machine resolves through it again (%s)' "$2" ;;

    upstream_1) printf '%s' 'Cloudflare and Quad9, encrypted (DNS over TLS), whichever is faster' ;;
    upstream_2) printf '%s' 'Cloudflare, encrypted' ;;
    upstream_3) printf '%s' 'Quad9, encrypted (also blocks known malware domains)' ;;
    upstream_4) printf '%s' 'Google, encrypted' ;;
    upstream_5) printf '%s' 'Mullvad, encrypted' ;;
    upstream_6) printf '%s' 'AdGuard, encrypted (also blocks ads)' ;;
    upstream_7) printf '%s' 'Cloudflare and Quad9, plain DNS (for networks that block port 853)' ;;
    upstream_8) printf 'your own: %s' "$2" ;;
    upstream_9) printf '%s' 'Alibaba (AliDNS, plain DNS) and Tencent (DNSPod, encrypted), whichever is faster' ;;
    list_1) printf '%s' 'HaGeZi Pro: ads, trackers, and more; the balanced choice' ;;
    list_2) printf '%s' 'HaGeZi Light: fewer names, the safest picks' ;;
    list_3) printf '%s' 'HaGeZi Pro++: stricter, may need an occasional allow' ;;
    list_4) printf '%s' 'HaGeZi Threat Intelligence: malware, phishing, scams' ;;
    list_5) printf "%s" "Steven Black's unified hosts: ads and malware" ;;
    list_6) printf '%s' 'OISD small: ads, low false positives' ;;
    privacy_0) printf '%s' 'everything: which device asked for what' ;;
    privacy_1) printf '%s' 'queries without the names asked for' ;;
    privacy_2) printf '%s' 'queries without names or devices' ;;
    privacy_3) printf '%s' 'counts only' ;;

    press_enter) printf '%s' 'Press Enter (or type skip) to keep the value in [brackets].' ;;
    builds_title) printf '%s' '1. Builds' ;;
    build_releases) printf '%s' 'Releases (tested, tagged versions)' ;;
    build_edge) printf '%s' 'Edge (every build from main: newest features, less tested)' ;;
    upstreams_title) printf '%s' '2. Where answers come from (upstream DNS servers)' ;;
    upstream_own) printf '%s' 'Your own server (an address like 192.168.1.1, tls://..., or https://...)' ;;
    lists_title) printf '%s' '3. Starting blocklists (more can be added later on the Lists page)' ;;
    list_none) printf '%s' 'None for now' ;;
    retry_lists) printf '%s' '  Please type numbers from 0 to 6.' ;;
    listen_title) printf '%s' '4. Where DNS listens' ;;
    listen_every) printf '%s' 'Every address of this machine, port 53' ;;
    listen_one) printf '%s' 'One address only' ;;
    resolved_title) printf '%s' '5. systemd-resolved (Ubuntu, Debian, and others run it on 127.0.0.53:53)' ;;
    ask_disable_stub_guided) printf '%s' '   If it holds port 53, turn its stub listener off so Wayline can use it?' ;;
    admin_title) printf '%s' '6. The first admin' ;;
    admin_later) printf '%s' 'Later: open the web UI and use a one-time setup token' ;;
    admin_now) printf '%s' 'Now: choose a username and password' ;;
    ask_username) printf '%s' '   Username' ;;
    ask_password) printf '%s' '   Password (at least 10 characters): ' ;;
    ask_password_again) printf '\n   Again: ' ;;
    err_password_short) printf '%s' '   Too short.' ;;
    err_password_mismatch) printf "%s" "   They don't match." ;;
    say_fallback_token) printf '%s' '   Falling back to a setup token.' ;;
    qlog_title) printf '%s' '7. The query log' ;;
    ask_retention) printf '%s' '   Keep it for how many days' ;;
    retry_days) printf '%s' '  Please type a number of days from 1 to 400.' ;;
    qlog_records) printf '%s' '   What it records:' ;;

    ask_which) printf '%s' 'Which' ;;
    ask_which_indented) printf '%s' '   Which' ;;
    ask_which_multi) printf '%s' '   Which (one or more, e.g. 1 4)' ;;
    ask_address) printf '%s' '   Address' ;;
    ask_tls_name) printf '%s' '   Name on its TLS certificate (e.g. dns.example.com)' ;;
    ask_install) printf '%s' 'Install with these settings?' ;;
    nothing_installed) printf '%s' 'Nothing was installed.' ;;

    summary_title) printf '%s' 'Summary:' ;;
    summary_builds) printf '  Builds:      %s' "$2" ;;
    summary_upstreams) printf '  Upstreams:   %s' "$2" ;;
    summary_blocklists_none) printf '%s' '  Blocklists:  none for now' ;;
    summary_blocklist) printf '  Blocklist:   %s' "$2" ;;
    summary_listen) printf '  DNS listens: %s, port 53' "$2" ;;
    summary_resolved) printf '  resolved:    %s' "$2" ;;
    summary_resolved_off) printf '%s' 'turn its stub listener off if it holds port 53' ;;
    summary_resolved_leave) printf '%s' 'leave it as is' ;;
    summary_admin) printf '  First admin: %s' "$2" ;;
    summary_admin_created) printf '%s (created now)' "$2" ;;
    summary_admin_token) printf '%s' 'a setup token for the web UI' ;;
    summary_qlog) printf '  Query log:   %s days; %s' "$2" "$3" ;;
    value_edge) printf '%s' 'edge' ;;
    value_releases) printf '%s' 'releases' ;;
    value_every_address) printf '%s' 'every address' ;;

    config_header_1) printf '%s' '# Wayline config written by install.sh (guided setup). Every key is optional: see' ;;
    config_header_2) printf '%s' '# docs/configuration.md. Check edits with: wayline config check /etc/wayline/wayline.toml' ;;
    config_header_3) printf '%s' '# Upstreams, lists, and groups can also be changed in the web UI (http://<this machine>:8053/).' ;;
    config_upstreams) printf '# Where answers come from: %s.' "$2" ;;
    config_list) printf '# %s.' "$2" ;;
    config_qlog) printf '# The query log: kept %s days; it records %s.' "$2" "$3" ;;
    wrote_config) printf 'Wrote %s' "$2" ;;

    welcome) printf '%s' 'Welcome to Wayline.' ;;
    welcome_recommended) printf '%s' '  1) Install with the recommended settings (encrypted upstreams, a balanced blocklist)' ;;
    welcome_walk) printf '%s' '  2) Walk me through the options' ;;

    err_armv6) printf '%s' "ARMv6 (Pi Zero W / Pi 1) isn't supported; a Pi Zero 2 W, 3, 4, or 5 is" ;;
    err_no_release_binary) printf 'no release binary for %s' "$2" ;;
    err_fetch_tool) printf '%s' 'curl or wget is required' ;;
    say_installing_minisign) printf '%s' 'Installing minisign (verifies the release signature)' ;;
    err_minisign) printf '%s' 'minisign is required to verify the download; install it and re-run' ;;
    err_hash_admin) printf "%s" "couldn't hash the admin password" ;;

    refusal_not_root_owned) printf 'install location is not root-owned: %s belongs to another user or can be written by its group or others (on older Debian and Raspberry Pi OS images /usr/local is root:staff 2775: sudo chmod g-w /usr/local /usr/local/bin, or install to a prefix only root can write with WAYLINE_PREFIX)' "$2" ;;
    refusal_api_off) printf "%s" "the update service needs the API: it checks the node's /readyz to see that a new build came up, and [api] enabled = false leaves it nothing to ask (turn the API on, or upgrade this node by hand)" ;;
    refusal_data_home) printf 'the data directory %s is under /home or /root: move [node] data_dir out of the home folders' "$2" ;;
    refusal_parent_not_root) printf "the data directory's parent folder is not root-owned (%s belongs to another user or can be written by its group or others)" "$2" ;;
    refusal_edge) printf 'this node runs an edge build (%s): pass --edge to stay on edge builds, or --stable to move it to the stable channel (the newest release, which may be older than the edge build you run now)' "$2" ;;
    cluster_err_why) printf -- '--cluster-updates: %s. Nothing was changed.' "$2" ;;
    cluster_err_why_plain) printf -- '--cluster-updates: %s' "$2" ;;
    cluster_err_datadir) printf '%s' '--cluster-updates needs [node] data_dir in /etc/wayline/wayline.toml to be a plain absolute path (letters, digits, . _ - /). Nothing was changed.' ;;
    cluster_err_api) printf '%s' '--cluster-updates needs [api] listen in /etc/wayline/wayline.toml to be a plain IP address and port. Nothing was changed.' ;;
    cluster_err_needs) printf '%s' '--cluster-updates needs [node] data_dir in /etc/wayline/wayline.toml to be a plain absolute path (letters, digits, . _ - /), and [api] listen a plain IP address and port' ;;
    say_updates_unavailable) printf "%s" "Updates from the cluster aren't installed: [node] data_dir isn't a plain absolute path (letters, digits, . _ - /), or [api] listen isn't a plain IP address and port" ;;
    say_updates_not_running) printf "WARNING: updates from the cluster are on (wayline-update.path, %s channel), but the service isn't running, so its health check couldn't be tried: once it runs, check that curl -fsS '%s' answers before asking for an update, or every update is rolled back" "$2" "$3" ;;

    say_downloading) printf 'Downloading %s (%s) from %s' "$2" "$3" "$4" ;;
    err_no_stable) printf '%s' 'no stable release found (there may not be one yet): try --edge' ;;
    err_download_sums) printf 'cannot download %s' "$2" ;;
    err_signature) printf "%s" "the release signature doesn't verify: not installing" ;;
    err_no_checksum) printf 'SHA256SUMS has no entry for %s' "$2" ;;
    err_checksum) printf 'checksum mismatch for %s: not installing' "$2" ;;
    err_binary_runs) printf "%s" "the downloaded binary doesn't run on this machine" ;;
    say_verified) printf 'Verified %s (signature and SHA-256)' "$2" ;;
    say_update_channel) printf 'Update channel: %s (from %s)' "$2" "$3" ;;
    channel_from_edge) printf '%s' '--edge' ;;
    channel_from_version) printf '%s' 'the version installed; --edge sets edge' ;;
    say_creating_user) printf '%s' 'Creating the wayline system user' ;;
    say_writing_config) printf '%s' 'Writing a starter config to /etc/wayline/wayline.toml' ;;
    err_config_check) printf '%s' '/etc/wayline/wayline.toml has errors (wayline config check /etc/wayline/wayline.toml)' ;;

    say_ss_missing) printf "%s" "ss isn't installed: not checking that port 53 is free" ;;
    say_no_listener) printf '%s' 'The config has no listener on port 53: not waiting for it' ;;
    say_ss_cant_list) printf "%s" "ss can't list sockets here: not checking that port 53 is free" ;;
    say_awk_cant_read) printf "%s" "awk can't read the socket list here: not checking that port 53 is free" ;;
    say_bad_port_wait) printf "WAYLINE_PORT_WAIT=%s isn't a whole number of seconds from 0 to 300: waiting up to 15s" "$2" ;;
    say_waiting_port) printf 'Waiting up to %ss for port 53 to be free' "$2" ;;
    say_port_free) printf '%s' 'Port 53 is free' ;;
    say_port_held) printf 'Port 53 is still held after %ss, by:' "$2" ;;
    say_starting_anyway) printf "%s" "Starting Wayline anyway. If it can't bind, stop what holds port 53 (or set [[listen]] in /etc/wayline/wayline.toml to an address it doesn't hold), then: sudo systemctl restart wayline" ;;

    ask_disable_stub) printf '%s' 'systemd-resolved is listening on 127.0.0.53:53. Turn its stub listener off so Wayline can use port 53? [Y/n] ' ;;
    say_turning_off) printf "%s" "Turning off systemd-resolved's stub listener (this machine now resolves through Wayline)" ;;
    say_leaving_resolved) printf "%s" "Leaving systemd-resolved as is: if port 53 is busy, set [[listen]] to this machine's LAN address" ;;

    say_running) printf '%s' 'Wayline is running' ;;
    say_cluster_on) printf 'Updates from the cluster are on (wayline-update.path, %s channel); the health check after each update asks %s, which answers now' "$2" "$3" ;;
    say_port_busy) printf '%s' 'Port 53 was still held when the service started (see above): that is the likely reason.' ;;
    say_cluster_off) printf "Updates from the cluster stay off: %s didn't answer 200, and the update service's health check would roll every update back. Check [api] listen, and that [access] allowed_networks lets this host in." "$2" ;;
    err_not_ready) printf '%s' "the service didn't become ready (journalctl -u wayline)" ;;
    footer_web) printf '  Web UI:      http://%s:8053/' "$2" ;;
    footer_first) printf '  First admin: %s' "$2" ;;
    footer_test) printf '  Test:        dig @%s example.com' "$2" ;;
    footer_updates) printf '  Updates:     %s' "$2" ;;
    footer_updates_cluster) printf '               or from the cluster: sudo sh install.sh %s' "$2" ;;
    footer_router) printf "  Then point your router's DHCP DNS setting at %s." "$2" ;;
    footer_first_created) printf 'sign in as %s' "$2" ;;
    footer_first_token) printf 'sudo -u wayline %s auth setup-token -c /etc/wayline/wayline.toml' "$2" ;;
    self_update_edge) printf '%s' 'sudo wayline self-update --channel edge --restart' ;;
    self_update_stable) printf '%s' 'sudo wayline self-update --restart   (--channel edge for builds from main)' ;;
    again_edge) printf '%s' '--edge --cluster-updates' ;;
    again_stable) printf '%s' '--cluster-updates' ;;
    val_this_machine) printf '%s' '<this machine>' ;;
    val_this_machine_plain) printf '%s' 'this machine' ;;
    val_the_node) printf '%s' 'the node' ;;
    *) return 1 ;;
  esac
}

msg_zh_hans() {
  case "$1" in
    err_config_only_file) printf '%s' '--config-only 需要一个文件名' ;;
    err_lang_missing) printf '%s' '--lang 需要一个语言标签' ;;
    err_unknown_option) printf '未知选项 %s（见 --help）' "$2" ;;
    err_lang) printf '未知语言 %s（支持：en、zh-Hans；其他标签目前只是占位，会显示英文）' "$2" ;;
    err_root) printf '%s' '请以 root 身份运行（sudo sh install.sh）' ;;
    err_linux) printf '%s' '仅支持 Linux' ;;
    err_systemd) printf '%s' '需要 systemd（或改用容器镜像）' ;;
    err_root_uninstall) printf '%s' '请以 root 身份运行（sudo sh install.sh --uninstall）' ;;

    ask_default_suffix) printf ' [%s]： ' "$2" ;;
    prompt_yes_no) printf '%s' '（y/n）' ;;
    retry_number_zero) printf '  请输入 0 到 %s 之间的编号。' "$2" ;;
    retry_number) printf '  请输入 1 到 %s 之间的编号。' "$2" ;;
    retry_yes_no) printf '%s' '  请输入 y（是）或 n（否）。' ;;

    uninstall_resolver_intro) printf '安装时关闭了 systemd-resolved 的 stub 监听器，以便 Wayline 使用 53 端口，\n并把本机自身的查询指向了 Wayline。没有 Wayline，这些查询将无处可去。' ;;
    ask_restore_resolver) printf '要把 systemd-resolved 恢复为本机的解析器吗？' ;;
    ask_purge) printf '同时删除配置和数据（/etc/wayline、/var/lib/wayline：用户、查询日志、列表）吗？' ;;
    say_stopping) printf '%s' '正在停止并移除 wayline 服务' ;;
    say_removed_binary) printf '已移除 %s' "$2" ;;
    say_left_resolver) printf '按安装时的设置保留了 systemd-resolved：%s 仍将查询指向 127.0.0.1' "$2" ;;
    say_deleted) printf '%s' '已删除 /etc/wayline、/var/lib/wayline 和 wayline 用户' ;;
    say_kept) printf '%s' '已保留 /etc/wayline 和 /var/lib/wayline（再次安装会沿用；--purge 会删除）' ;;
    say_uninstalled) printf '%s' 'Wayline 已卸载。如果路由器此前把 DNS 指向这台机器，请改回原来的服务器。' ;;
    say_restored_resolver) printf '已恢复 systemd-resolved：本机重新通过它解析域名（%s）' "$2" ;;

    upstream_1) printf '%s' 'Cloudflare 和 Quad9，加密（DNS over TLS），取较快的一个' ;;
    upstream_2) printf '%s' 'Cloudflare，加密' ;;
    upstream_3) printf '%s' 'Quad9，加密（也会拦截已知的恶意域名）' ;;
    upstream_4) printf '%s' 'Google，加密' ;;
    upstream_5) printf '%s' 'Mullvad，加密' ;;
    upstream_6) printf '%s' 'AdGuard，加密（也会拦截广告）' ;;
    upstream_7) printf '%s' 'Cloudflare 和 Quad9，明文 DNS（适用于封锁 853 端口的网络）' ;;
    upstream_8) printf '你自己的：%s' "$2" ;;
    upstream_9) printf '%s' '阿里（AliDNS，明文 DNS）和腾讯（DNSPod，加密），取较快的一个' ;;
    list_1) printf '%s' 'HaGeZi Pro：广告、跟踪器及其他；均衡之选' ;;
    list_2) printf '%s' 'HaGeZi Light：规则更少，最稳妥的选择' ;;
    list_3) printf '%s' 'HaGeZi Pro++：更严格，偶尔需要放行' ;;
    list_4) printf '%s' 'HaGeZi Threat Intelligence：恶意软件、钓鱼、诈骗' ;;
    list_5) printf '%s' 'Steven Black 合并 hosts：广告和恶意软件' ;;
    list_6) printf '%s' 'OISD small：广告，误杀少' ;;
    privacy_0) printf '%s' '全部：哪台设备查询了什么' ;;
    privacy_1) printf '%s' '查询记录不含所查域名' ;;
    privacy_2) printf '%s' '查询记录不含域名和设备' ;;
    privacy_3) printf '%s' '只保留计数' ;;

    press_enter) printf '%s' '按回车（或输入 skip）保留 [方括号] 中的值。' ;;
    builds_title) printf '%s' '1. 构建版本' ;;
    build_releases) printf '%s' '正式版（经过测试、带标签的版本）' ;;
    build_edge) printf '%s' 'Edge（main 的每次构建：最新功能，测试较少）' ;;
    upstreams_title) printf '%s' '2. 解析结果的来源（上游 DNS 服务器）' ;;
    upstream_own) printf '%s' '你自己的服务器（地址如 192.168.1.1、tls://... 或 https://...）' ;;
    lists_title) printf '%s' '3. 初始拦截列表（之后可在“列表”页面添加更多）' ;;
    list_none) printf '%s' '暂时不要' ;;
    retry_lists) printf '%s' '  请输入 0 到 6 之间的编号。' ;;
    listen_title) printf '%s' '4. DNS 监听位置' ;;
    listen_every) printf '%s' '本机的所有地址，53 端口' ;;
    listen_one) printf '%s' '仅一个地址' ;;
    resolved_title) printf '%s' '5. systemd-resolved（Ubuntu、Debian 等会让它监听 127.0.0.53:53）' ;;
    ask_disable_stub_guided) printf '%s' '   如果它占用了 53 端口，要关闭它的 stub 监听器，让 Wayline 使用该端口吗？' ;;
    admin_title) printf '%s' '6. 第一个管理员' ;;
    admin_later) printf '%s' '稍后：打开 Web 界面，使用一次性设置令牌' ;;
    admin_now) printf '%s' '现在：设置用户名和密码' ;;
    ask_username) printf '%s' '   用户名' ;;
    ask_password) printf '%s' '   密码（至少 10 个字符）：' ;;
    ask_password_again) printf '\n   再输入一次：' ;;
    err_password_short) printf '%s' '   太短了。' ;;
    err_password_mismatch) printf '%s' '   两次输入不一致。' ;;
    say_fallback_token) printf '%s' '   改用设置令牌。' ;;
    qlog_title) printf '%s' '7. 查询日志' ;;
    ask_retention) printf '%s' '   保留多少天' ;;
    retry_days) printf '%s' '  请输入 1 到 400 之间的天数。' ;;
    qlog_records) printf '%s' '   记录内容：' ;;

    ask_which) printf '%s' '选择' ;;
    ask_which_indented) printf '%s' '   选择' ;;
    ask_which_multi) printf '%s' '   选择（可多选，例如 1 4）' ;;
    ask_address) printf '%s' '   地址' ;;
    ask_tls_name) printf '%s' '   TLS 证书上的名称（例如 dns.example.com）' ;;
    ask_install) printf '%s' '按这些设置安装吗？' ;;
    nothing_installed) printf '%s' '未安装任何内容。' ;;

    summary_title) printf '%s' '摘要：' ;;
    summary_builds) printf '  构建版本：  %s' "$2" ;;
    summary_upstreams) printf '  上游：      %s' "$2" ;;
    summary_blocklists_none) printf '%s' '  拦截列表：  暂时不要' ;;
    summary_blocklist) printf '  拦截列表：  %s' "$2" ;;
    summary_listen) printf '  DNS 监听：  %s，53 端口' "$2" ;;
    summary_resolved) printf '  resolved：  %s' "$2" ;;
    summary_resolved_off) printf '%s' '若它占用 53 端口，关闭其 stub 监听器' ;;
    summary_resolved_leave) printf '%s' '保持原样' ;;
    summary_admin) printf '  第一个管理员：%s' "$2" ;;
    summary_admin_created) printf '%s（现在创建）' "$2" ;;
    summary_admin_token) printf '%s' '用于 Web 界面的一次性设置令牌' ;;
    summary_qlog) printf '  查询日志：  保留 %s 天；%s' "$2" "$3" ;;
    value_edge) printf '%s' 'edge' ;;
    value_releases) printf '%s' '正式版' ;;
    value_every_address) printf '%s' '所有地址' ;;

    config_header_1) printf '%s' '# 由 install.sh（引导式设置）生成的 Wayline 配置。所有键都是可选的，详见' ;;
    config_header_2) printf '%s' '# docs/configuration.md。修改后请检查：wayline config check /etc/wayline/wayline.toml' ;;
    config_header_3) printf '%s' '# 上游、列表和分组也可以在 Web 界面中修改（http://<本机>:8053/）。' ;;
    config_upstreams) printf '# 解析结果的来源：%s。' "$2" ;;
    config_list) printf '# %s。' "$2" ;;
    config_qlog) printf '# 查询日志：保留 %s 天；记录内容：%s。' "$2" "$3" ;;
    wrote_config) printf '已写入 %s' "$2" ;;

    welcome) printf '%s' '欢迎使用 Wayline。' ;;
    welcome_recommended) printf '%s' '  1) 使用推荐设置安装（加密上游、均衡的拦截列表）' ;;
    welcome_walk) printf '%s' '  2) 逐项引导我选择' ;;

    err_armv6) printf '%s' '不支持 ARMv6（Pi Zero W / Pi 1）；请使用 Pi Zero 2 W、3、4 或 5' ;;
    err_no_release_binary) printf '没有适用于 %s 的发布二进制文件' "$2" ;;
    err_fetch_tool) printf '%s' '需要 curl 或 wget' ;;
    say_installing_minisign) printf '%s' '正在安装 minisign（用于验证发布签名）' ;;
    err_minisign) printf '%s' '验证下载需要 minisign；请安装后重试' ;;
    err_hash_admin) printf '%s' '无法为管理员密码生成哈希' ;;

    refusal_not_root_owned) printf '安装位置不属于 root：%s 属于其他用户，或可被其所属组或其他用户写入（在较旧的 Debian 和 Raspberry Pi OS 镜像上 /usr/local 是 root:staff 2775：请执行 sudo chmod g-w /usr/local /usr/local/bin，或用 WAYLINE_PREFIX 安装到仅 root 可写的前缀）' "$2" ;;
    refusal_api_off) printf '%s' '更新服务需要 API：它通过节点的 /readyz 确认新构建已启动，而 [api] enabled = false 让它无从检查（请开启 API，或手动升级此节点）' ;;
    refusal_data_home) printf '数据目录 %s 位于 /home 或 /root 下：请把 [node] data_dir 移出主目录' "$2" ;;
    refusal_parent_not_root) printf '数据目录的上级目录不属于 root（%s 属于其他用户，或可被其所属组或其他用户写入）' "$2" ;;
    refusal_edge) printf '此节点运行的是 edge 构建（%s）：请加 --edge 继续使用 edge 构建，或加 --stable 将其切换到稳定通道（最新正式版，可能比当前运行的 edge 构建更旧）' "$2" ;;
    cluster_err_why) printf -- '--cluster-updates：%s。未做任何更改。' "$2" ;;
    cluster_err_why_plain) printf -- '--cluster-updates：%s' "$2" ;;
    cluster_err_datadir) printf '%s' '--cluster-updates 要求 /etc/wayline/wayline.toml 中的 [node] data_dir 是普通的绝对路径（字母、数字、. _ - /）。未做任何更改。' ;;
    cluster_err_api) printf '%s' '--cluster-updates 要求 /etc/wayline/wayline.toml 中的 [api] listen 是普通的 IP 地址和端口。未做任何更改。' ;;
    cluster_err_needs) printf '%s' '--cluster-updates 要求 /etc/wayline/wayline.toml 中的 [node] data_dir 是普通的绝对路径（字母、数字、. _ - /），并且 [api] listen 是普通的 IP 地址和端口' ;;
    say_updates_unavailable) printf '%s' '集群更新未安装：[node] data_dir 不是普通的绝对路径（字母、数字、. _ - /），或 [api] listen 不是普通的 IP 地址和端口' ;;
    say_updates_not_running) printf '警告：集群更新已开启（wayline-update.path，%s 通道），但服务未运行，因此无法测试其健康检查：服务运行后，请先确认 curl -fsS '\''%s'\'' 有应答，再请求更新，否则每次更新都会被回滚' "$2" "$3" ;;

    say_downloading) printf '正在从 %s 下载 %s（%s）' "$4" "$2" "$3" ;;
    err_no_stable) printf '%s' '未找到正式版（可能尚未发布）：请试试 --edge' ;;
    err_download_sums) printf '无法下载 %s' "$2" ;;
    err_signature) printf '%s' '发布签名验证失败：不安装' ;;
    err_no_checksum) printf 'SHA256SUMS 中没有 %s 的条目' "$2" ;;
    err_checksum) printf '%s 的校验和不匹配：不安装' "$2" ;;
    err_binary_runs) printf '%s' '下载的二进制文件无法在此机器上运行' ;;
    say_verified) printf '已验证 %s（签名和 SHA-256）' "$2" ;;
    say_update_channel) printf '更新通道：%s（来自 %s）' "$2" "$3" ;;
    channel_from_edge) printf '%s' '--edge' ;;
    channel_from_version) printf '%s' '所安装的版本；--edge 会设为 edge' ;;
    say_creating_user) printf '%s' '正在创建 wayline 系统用户' ;;
    say_writing_config) printf '%s' '正在写入初始配置 /etc/wayline/wayline.toml' ;;
    err_config_check) printf '%s' '/etc/wayline/wayline.toml 有错误（wayline config check /etc/wayline/wayline.toml）' ;;

    say_ss_missing) printf '%s' '未安装 ss：不检查 53 端口是否空闲' ;;
    say_no_listener) printf '%s' '配置中没有监听 53 端口的地址：不等待该端口' ;;
    say_ss_cant_list) printf '%s' '此处 ss 无法列出套接字：不检查 53 端口是否空闲' ;;
    say_awk_cant_read) printf '%s' '此处 awk 无法读取套接字列表：不检查 53 端口是否空闲' ;;
    say_bad_port_wait) printf 'WAYLINE_PORT_WAIT=%s 不是 0 到 300 的整数秒：改为最多等待 15 秒' "$2" ;;
    say_waiting_port) printf '正在等待 53 端口空闲，最多 %s 秒' "$2" ;;
    say_port_free) printf '%s' '53 端口已空闲' ;;
    say_port_held) printf '等待 %s 秒后 53 端口仍被占用，占用者：' "$2" ;;
    say_starting_anyway) printf '%s' '仍将启动 Wayline。如果绑定失败，请停止占用 53 端口的进程（或把 /etc/wayline/wayline.toml 中的 [[listen]] 改为它未占用的地址），然后执行：sudo systemctl restart wayline' ;;

    ask_disable_stub) printf '%s' 'systemd-resolved 正在监听 127.0.0.53:53。要关闭它的 stub 监听器，让 Wayline 使用 53 端口吗？[Y/n] ' ;;
    say_turning_off) printf '%s' '正在关闭 systemd-resolved 的 stub 监听器（本机从此通过 Wayline 解析）' ;;
    say_leaving_resolved) printf '%s' '保持 systemd-resolved 原样：如果 53 端口被占用，请把 [[listen]] 设为本机的局域网地址' ;;

    say_running) printf '%s' 'Wayline 正在运行' ;;
    say_cluster_on) printf '集群更新已开启（wayline-update.path，%s 通道）；每次更新后的健康检查会访问 %s，该地址现在有应答' "$2" "$3" ;;
    say_port_busy) printf '%s' '服务启动时 53 端口仍被占用（见上）：这很可能就是原因。' ;;
    say_cluster_off) printf '集群更新保持关闭：%s 未返回 200，更新服务的健康检查会把每次更新回滚。请检查 [api] listen，以及 [access] allowed_networks 是否允许此主机访问。' "$2" ;;
    err_not_ready) printf '%s' '服务未能就绪（journalctl -u wayline）' ;;
    footer_web) printf '  Web 界面：    http://%s:8053/' "$2" ;;
    footer_first) printf '  第一个管理员：%s' "$2" ;;
    footer_test) printf '  测试：        dig @%s example.com' "$2" ;;
    footer_updates) printf '  更新：        %s' "$2" ;;
    footer_updates_cluster) printf '                或从集群更新：sudo sh install.sh %s' "$2" ;;
    footer_router) printf '  然后，把路由器的 DHCP DNS 设置指向 %s。' "$2" ;;
    footer_first_created) printf '使用 %s 登录' "$2" ;;
    footer_first_token) printf 'sudo -u wayline %s auth setup-token -c /etc/wayline/wayline.toml' "$2" ;;
    self_update_edge) printf '%s' 'sudo wayline self-update --channel edge --restart' ;;
    self_update_stable) printf '%s' 'sudo wayline self-update --restart   （来自 main 的构建请加 --channel edge）' ;;
    again_edge) printf '%s' '--edge --cluster-updates' ;;
    again_stable) printf '%s' '--cluster-updates' ;;
    val_this_machine) printf '%s' '<本机>' ;;
    val_this_machine_plain) printf '%s' '本机' ;;
    val_the_node) printf '%s' '该节点' ;;
    *) return 1 ;;
  esac
}

msg() { # key [arg...] — the text with a newline; English when the language has no such key
  case "$UI_LANG" in
    zh-Hans) msg_zh_hans "$@" || msg_en "$@" ;;
    *) msg_en "$@" ;;   # a placeholder language: English until its catalog exists
  esac || printf '%s' "$1"
  printf '\n'
}
msgf() { # key [arg...] — the text without a newline (a prompt)
  case "$UI_LANG" in
    zh-Hans) msg_zh_hans "$@" || msg_en "$@" ;;
    *) msg_en "$@" ;;
  esac || printf '%s' "$1"
}
say_msg() { _i18n_key=$1; shift; say "$(msg "$_i18n_key" "$@")"; }
die_msg() { _i18n_key=$1; shift; die "$(msg "$_i18n_key" "$@")"; }
# END i18n

# The --help text in Simplified Chinese. The English one is the comment block at the top of this
# file; keep the two in step when an option or an environment variable changes (deploy/systemd/
# guided-e2e.sh checks that both name the same ones).
usage_zh_hans() {
  cat <<'EOF'
用法：sudo sh install.sh [选项]

下载适用于本机的静态二进制文件，验证发布签名（minisign）和二进制文件的 SHA-256，创建
wayline 系统用户，安装加固的 systemd 单元和初始配置（已有配置不会被覆盖），然后启动服务。
再次运行会升级二进制文件（也可以使用 wayline self-update）。

在终端中，全新安装会先询问：使用推荐设置（按回车），或逐项选择（构建版本、上游、
拦截列表、监听地址、systemd-resolved、第一个管理员、查询日志），每项都显示默认值
（按回车或输入 skip 保留）。

选项：
  --edge                   跟随 main 的构建，而不是带标签的正式版
  --stable                 跟随带标签的正式版（默认）。在运行 edge 构建的节点上使用
                           --cluster-updates 时，必须给出 --edge 或 --stable 之一。
  --yes                    跳过引导式提问：使用推荐设置。（在终端中，关于
                           systemd-resolved stub 监听器的问题仍会询问，除非用
                           --disable-resolved-stub 回答。）
  --interactive            即使没有终端也提问，从标准输入读取回答
  --lang TAG               问题和消息的语言：en 或 zh-Hans（简体中文，不区分大小写）。
                           未指定 --lang 或 WAYLINE_LANG 时，简体中文的系统 locale（LANG 或
                           LC_ALL：zh_CN、zh_SG、zh_Hans）会选用 zh-Hans，其他 locale 显示英文；
                           --lang en（或 WAYLINE_LANG=en）强制使用英文。其他标签目前只是占位，
                           会显示英文。
  --config-only FILE       提问，把配置写入 FILE 后停止（不需要 root）
  --disable-resolved-stub  关闭 systemd-resolved 在 127.0.0.53:53 上的 stub 监听器
                           （它占用 53 端口时需要；否则会交互询问）。安装随后最多等待
                           15 秒，直到 53 端口空闲再启动服务；若仍被占用，会说明是谁占用。
  --no-start               安装，但不启用也不启动服务
  --cluster-updates        允许集群在此节点上安装新版本：启用 wayline-update.path
                           （REQ: OPS-014）。默认关闭；再次运行会保持原状。
                           `wayline ctl upgrade` 和 Helm chart 的 upgradeHook 会使用它。
                           单元会按配置的 [node] data_dir（只监视 <data_dir>/update/）、
                           [api] 地址（更新后的健康检查）和更新通道（--edge：edge，
                           否则为已安装版本的通道）写入。以下情况会被拒绝：二进制文件
                           所在目录不是仅 root 可写，数据目录位于 /home 或 /root 下，
                           或其上级目录不是仅 root 可写，API 关闭，节点在 [api] 地址
                           上无应答；以及节点运行 edge 构建但未给 --edge（继续 edge）
                           或 --stable（切换到正式版）。
  --uninstall              停止并移除服务、其单元和二进制文件；如果安装改动过
                           systemd-resolved，会询问是否恢复；除非另有说明，保留
                           /etc/wayline 和 /var/lib/wayline
  --purge                  与 --uninstall 一起使用：同时删除配置、数据和用户
  --keep-resolver          与 --uninstall 一起使用：保持安装所设置的 systemd-resolved 状态
环境变量（镜像、语言和测试）：WAYLINE_RELEASE_URL（发布文件的基准 URL）、
WAYLINE_RELEASE_PUBKEY（minisign 公钥）、WAYLINE_PREFIX（默认 /usr/local）、
WAYLINE_LANG（同 --lang）、WAYLINE_PORT_WAIT（关闭 stub 监听器后等待 53 端口的秒数；
默认 15）。
EOF
}

while [ $# -gt 0 ]; do
  case "$1" in
    --edge) CHANNEL=edge; CHANNEL_FLAG=edge ;;
    --stable) CHANNEL=stable; CHANNEL_FLAG=stable ;;
    --disable-resolved-stub) DISABLE_STUB=yes ;;
    --no-start) START=no ;;
    --cluster-updates) CLUSTER_UPDATES=yes ;;
    --yes|-y) INTERACTIVE=no ;;
    --interactive) INTERACTIVE=yes ;;
    --lang)
      shift
      { [ $# -gt 0 ] && [ -n "$1" ]; } || die_msg err_lang_missing
      ui_lang_valid "$1" || die_msg err_lang "$1"
      UI_LANG="$(ui_lang_tag "$1")" ;;
    --config-only) shift; [ $# -gt 0 ] || die_msg err_config_only_file; CONFIG_ONLY=$1 ;;
    --uninstall) UNINSTALL=yes ;;
    --purge) PURGE=yes ;;
    --keep-resolver) RESTORE_RESOLVER=no ;;
    -h|--help)
      # REQ: OPS-004 — in the language of the last valid --lang, before or after --help; nothing else
      # after --help is read.
      while [ $# -gt 1 ]; do
        shift
        if [ "$1" = --lang ] && [ $# -gt 1 ] && ui_lang_valid "$2"; then UI_LANG="$(ui_lang_tag "$2")"; fi
      done
      if [ "$UI_LANG" = zh-Hans ]; then usage_zh_hans
      else sed -n '2,/^set -eu$/{/^#/p;}' "$0"; fi
      exit 0 ;;
    *) die_msg err_unknown_option "$1" ;;
  esac
  shift
done

if [ -z "$CONFIG_ONLY" ]; then
  [ "$(id -u)" -eq 0 ] || die_msg err_root
  [ "$(uname -s)" = Linux ] || die_msg err_linux
  command -v systemctl >/dev/null || die_msg err_systemd
fi

# Questions only for a new install, and only in a terminal (or with --interactive).
ASK=no
if [ -n "$CONFIG_ONLY" ] || [ ! -f /etc/wayline/wayline.toml ]; then
  case "$INTERACTIVE" in
    yes) ASK=yes ;;
    auto) if [ -t 0 ]; then ASK=yes; fi ;;
  esac
fi

# REQ: OPS-001, DOC-001 (T7.6) — the guided setup. In a terminal, a new install asks first:
# the recommended settings (Enter) or a walk through the options, each with its default shown
# (Enter or `skip` keeps it). Piped or automated installs (no terminal), --yes, and re-runs
# over an existing config skip these questions and behave as before (in a terminal, the one about
# systemd-resolved's stub listener is still asked below). --interactive asks even without a
# terminal, reading the answers from stdin (for automation and tests).

# BEGIN yes-no — REQ: OPS-004. deploy/systemd/guided-e2e.sh cuts this block out and runs it with the
# i18n block and answers of its own, so keep it self-contained (it needs msg, msgf and UI_LANG).
# One answer: REPLY is the reply, or the default for Enter, `skip`, or the end of input.
read_reply() { # default
  if ! IFS= read -r REPLY; then REPLY=; echo; fi
  REPLY="$(printf '%s' "$REPLY" | tr -d '\r' | sed 's/^[[:space:]]*//;s/[[:space:]]*$//')"
  case "$REPLY" in ''|skip|s|S) REPLY="$1" ;; esac
}

yes_no() { # key default(y/n) → 0 for yes
  msgf "$1"; msgf prompt_yes_no; msgf ask_default_suffix "$2"
  if [ "$UI_LANG" = zh-Hans ]; then
    _yn_key=$1; _yn_default=$2
    if yes_no_zh "$2" yes_no_again; then return 0; else return 1; fi
  fi
  read_reply "$2"
  case "$REPLY" in y|Y|yes|Yes|YES) return 0 ;; *) return 1 ;; esac
}
yes_no_again() { msgf "$_yn_key"; msgf prompt_yes_no; msgf ask_default_suffix "$_yn_default"; }

# The answer to the [Y/n] question about systemd-resolved's stub listener (a re-run, or --yes, in a
# terminal), which is on screen: sets DISABLE_STUB.
stub_answer() {
  if [ "$UI_LANG" = zh-Hans ]; then
    if yes_no_zh y stub_again; then DISABLE_STUB=yes; else DISABLE_STUB=no; fi
    return 0
  fi
  read -r answer
  case "$answer" in n|N|no) DISABLE_STUB=no ;; *) DISABLE_STUB=yes ;; esac
}
stub_again() { msgf ask_disable_stub; }

# REQ: OPS-004 (ADR-214) — in Chinese, a yes/no answer typed in Chinese or with an input method's
# full-width letters means what it says, and anything else is asked again (three tries, then the
# default). English keeps its rule above, unchanged. (The patterns are quoted: a quoted string is
# read the same way in every locale's encoding.)
yes_no_zh() { # default(y/n) ask-again-function → 0 for yes; the question is already on screen
  _yn_tries=0
  while :; do
    read_reply "$1"
    case "$REPLY" in
      y|Y|yes|Yes|YES|'ｙ'|'Ｙ'|'是'|'是的'|'好'|'对') return 0 ;;
      n|N|no|No|NO|'ｎ'|'Ｎ'|'否'|'不'|'不要') return 1 ;;
    esac
    _yn_tries=$((_yn_tries + 1))
    if [ "$_yn_tries" -ge 3 ]; then
      if [ "$1" = y ]; then return 0; else return 1; fi
    fi
    msg retry_yes_no
    "$2"
  done
}
# END yes-no

ask() { # key default
  msgf "$1"; msgf ask_default_suffix "$2"
  read_reply "$2"
}

# REPLY, when it is a whole number, without its leading zeros (`08` is 8, `007` is 7, `00` is 0).
# `[ -le ]` reads them as decimal, but the answers go on as text: `08` would match no `case` (no
# upstream, so the config couldn't be written) and `retention_days = 007` isn't valid TOML.
plain_number() {
  case "$REPLY" in ''|*[!0123456789]*) return 0 ;; esac
  while [ "${#REPLY}" -gt 1 ] && [ "${REPLY#0}" != "$REPLY" ]; do REPLY="${REPLY#0}"; done
}

# A number from 1 to max (or 0 when zero is allowed); asks again on anything else, then gives up
# on the default after three tries (so piped answers can't loop).
choose() { # prompt default max [allow-zero]
  _tries=0
  while :; do
    ask "$1" "$2"
    plain_number
    case "$REPLY" in
      *[!0123456789]*|'') ;;
      *) if [ "$REPLY" -le "$3" ] && { [ "$REPLY" -ge 1 ] || [ "${4:-}" = zero ]; }; then return; fi ;;
    esac
    _tries=$((_tries + 1))
    if [ "$_tries" -ge 3 ]; then REPLY="$2"; return; fi
    if [ "${4:-}" = zero ]; then msg retry_number_zero "$3"; else msg retry_number "$3"; fi
  done
}

# The drop-in the install writes when it turns systemd-resolved's stub listener off; it also
# records what /etc/resolv.conf was, for --uninstall.
RESOLVED_DROPIN=/etc/systemd/resolved.conf.d/wayline.conf
RESOLV_BACKUP=/etc/resolv.conf.wayline-backup

# REQ: OPS-004 (T9.21) — puts systemd-resolved back as it was before the install: its stub
# listener on, and /etc/resolv.conf pointing where it did (the recorded link, the backed-up
# file, or, for installs from before the record, the usual stub link).
restore_resolver() {
  was="$(sed -n 's/^# resolv.conf was: //p' "$RESOLVED_DROPIN" 2>/dev/null | head -n 1)"
  rm -f "$RESOLVED_DROPIN"
  if [ "$was" = file ] && [ -f "$RESOLV_BACKUP" ]; then
    mv -f "$RESOLV_BACKUP" /etc/resolv.conf
  elif [ -n "$was" ] && [ "$was" != file ]; then
    ln -sf "$was" /etc/resolv.conf
  elif [ -e /run/systemd/resolve/stub-resolv.conf ]; then
    ln -sf /run/systemd/resolve/stub-resolv.conf /etc/resolv.conf
  fi
  systemctl restart systemd-resolved 2>/dev/null || true
  say_msg say_restored_resolver "$(readlink /etc/resolv.conf 2>/dev/null || echo /etc/resolv.conf)"
}

# REQ: OPS-004 (T9.21) — `--uninstall`: the reverse of an install. Asks (in a terminal) whether
# to restore systemd-resolved (if the install changed it) and whether to delete the config and
# data; without a terminal (or with --yes), restores the resolver and keeps the config and data.
uninstall() {
  [ "$(id -u)" -eq 0 ] || die_msg err_root_uninstall
  asking=no
  case "$INTERACTIVE" in
    yes) asking=yes ;;
    auto) if [ -t 0 ]; then asking=yes; fi ;;
  esac
  if [ -f "$RESOLVED_DROPIN" ] && [ "$RESTORE_RESOLVER" = ask ]; then
    RESTORE_RESOLVER=yes
    if [ "$asking" = yes ]; then
      msg uninstall_resolver_intro
      yes_no ask_restore_resolver y || RESTORE_RESOLVER=no
    fi
  fi
  if [ "$PURGE" = ask ]; then
    PURGE=no
    if [ "$asking" = yes ] && { [ -d /etc/wayline ] || [ -d /var/lib/wayline ]; }; then
      yes_no ask_purge n && PURGE=yes
    fi
  fi

  if systemctl list-unit-files wayline.service >/dev/null 2>&1; then
    say_msg say_stopping
    systemctl disable --now wayline >/dev/null 2>&1 || true
  fi
  systemctl disable --now wayline-update.path >/dev/null 2>&1 || true
  rm -f /etc/systemd/system/wayline.service /etc/systemd/system/wayline-update.path \
    /etc/systemd/system/wayline-update.service
  rm -rf /etc/systemd/system/wayline.service.d /var/lib/wayline-update
  systemctl daemon-reload
  systemctl reset-failed wayline >/dev/null 2>&1 || true
  rm -f "$PREFIX/bin/wayline" "$PREFIX/bin/wayline.old" "$PREFIX/bin/wayline.new"
  say_msg say_removed_binary "$PREFIX/bin/wayline"

  if [ -f "$RESOLVED_DROPIN" ]; then
    if [ "$RESTORE_RESOLVER" = yes ]; then
      restore_resolver
    else
      say_msg say_left_resolver "$RESOLVED_DROPIN"
    fi
  fi

  if [ "$PURGE" = yes ]; then
    rm -rf /etc/wayline /var/lib/wayline
    userdel wayline >/dev/null 2>&1 || true
    groupdel wayline >/dev/null 2>&1 || true
    say_msg say_deleted
  else
    say_msg say_kept
  fi
  say_msg say_uninstalled
}

if [ "$UNINSTALL" = yes ]; then
  uninstall
  exit 0
fi

# Defaults: what a plain `sudo sh install.sh` has always installed.
UPSTREAMS=1
LISTS=1
LISTEN_IP=
STUB_ANSWER=yes
ADMIN=token
ADMIN_USER=admin
ADMIN_PASS=
RETENTION=7
PRIVACY=0
CUSTOM_URL=
CUSTOM_SNI=

upstream_label() {
  msg "upstream_$1" "$CUSTOM_URL"
}

list_label() {
  msg "list_$1"
}

privacy_label() {
  msg "privacy_$1"
}

guided() {
  echo
  msg press_enter
  echo
  msg builds_title
  printf '   1) %s\n' "$(msg build_releases)"
  printf '   2) %s\n' "$(msg build_edge)"
  if [ "$CHANNEL" = edge ]; then _d=2; else _d=1; fi
  choose ask_which_indented "$_d" 2
  if [ "$REPLY" = 2 ]; then CHANNEL=edge; else CHANNEL=stable; fi
  CHANNEL_FLAG=$CHANNEL

  echo
  msg upstreams_title
  # REQ: OPS-004 — the numbers stay as they are (answer streams fed with --interactive rely on
  # them): a new choice takes the next number, after "your own server".
  for i in 1 2 3 4 5 6 7; do printf '   %s) %s\n' "$i" "$(upstream_label "$i")"; done
  printf '   8) %s\n' "$(msg upstream_own)"
  printf '   9) %s\n' "$(upstream_label 9)"
  choose ask_which_indented "$UPSTREAMS" 9
  UPSTREAMS=$REPLY
  if [ "$UPSTREAMS" = 8 ]; then
    ask ask_address "udp://192.168.1.1"
    CUSTOM_URL=$REPLY
    case "$CUSTOM_URL" in *://*) ;; *) CUSTOM_URL="udp://$CUSTOM_URL" ;; esac
    case "$CUSTOM_URL" in
      tls://[0-9]*|quic://[0-9]*)
        ask ask_tls_name "none"
        [ "$REPLY" = none ] || CUSTOM_SNI=$REPLY ;;
    esac
  fi

  echo
  msg lists_title
  for i in 1 2 3 4 5 6; do printf '   %s) %s\n' "$i" "$(list_label "$i")"; done
  printf '   0) %s\n' "$(msg list_none)"
  _ok=no
  _tries=0
  while [ "$_ok" = no ]; do
    ask ask_which_multi "$LISTS"
    _ok=yes
    for n in $(printf '%s' "$REPLY" | tr ',' ' '); do
      case "$n" in [0-6]) ;; *) _ok=no ;; esac
    done
    _tries=$((_tries + 1))
    if [ "$_ok" = no ] && [ "$_tries" -ge 3 ]; then REPLY=$LISTS; _ok=yes; fi
    if [ "$_ok" = no ]; then msg retry_lists; fi
  done
  LISTS=$(printf '%s' "$REPLY" | tr ',' ' ' | tr -s ' ')
  case " $LISTS " in *" 0 "*) LISTS=0 ;; esac

  echo
  msg listen_title
  printf '   1) %s\n' "$(msg listen_every)"
  printf '   2) %s\n' "$(msg listen_one)"
  choose ask_which_indented 1 2
  if [ "$REPLY" = 2 ]; then
    _ip="$(hostname -I 2>/dev/null | cut -d' ' -f1)"
    ask ask_address "${_ip:-127.0.0.1}"
    LISTEN_IP=$REPLY
  fi

  echo
  msg resolved_title
  if yes_no ask_disable_stub_guided y; then
    STUB_ANSWER=yes
  else
    STUB_ANSWER=no
  fi

  echo
  msg admin_title
  printf '   1) %s\n' "$(msg admin_later)"
  printf '   2) %s\n' "$(msg admin_now)"
  choose ask_which_indented 1 2
  if [ "$REPLY" = 2 ]; then
    ADMIN=create
    ask ask_username "admin"
    ADMIN_USER=$REPLY
    while :; do
      msgf ask_password
      if [ -t 0 ]; then stty -echo 2>/dev/null || true; fi
      IFS= read -r ADMIN_PASS || ADMIN_PASS=
      msgf ask_password_again
      IFS= read -r _again || _again=
      if [ -t 0 ]; then stty echo 2>/dev/null || true; fi
      echo
      if [ "${#ADMIN_PASS}" -lt 10 ]; then msg err_password_short
      elif [ "$ADMIN_PASS" != "$_again" ]; then msg err_password_mismatch
      else break; fi
      if [ ! -t 0 ]; then msg say_fallback_token; ADMIN=token; break; fi
    done
  fi

  echo
  msg qlog_title
  _tries=0
  while :; do
    ask ask_retention "$RETENTION"
    plain_number
    case "$REPLY" in *[!0123456789]*|'') ;; *) [ "$REPLY" -ge 1 ] && [ "$REPLY" -le 400 ] && break ;; esac
    _tries=$((_tries + 1))
    if [ "$_tries" -ge 3 ]; then REPLY=$RETENTION; break; fi
    msg retry_days
  done
  RETENTION=$REPLY
  msg qlog_records
  for i in 0 1 2 3; do printf '   %s) %s\n' "$i" "$(privacy_label "$i")"; done
  choose ask_which_indented "$PRIVACY" 3 zero
  PRIVACY=$REPLY
}

summary() {
  echo
  msg summary_title
  if [ "$CHANNEL" = edge ]; then msg summary_builds "$(msg value_edge)"
  else msg summary_builds "$(msg value_releases)"; fi
  msg summary_upstreams "$(upstream_label "$UPSTREAMS")"
  if [ "$LISTS" = 0 ]; then msg summary_blocklists_none
  else for n in $LISTS; do msg summary_blocklist "$(list_label "$n")"; done; fi
  if [ -n "$LISTEN_IP" ]; then _where=$LISTEN_IP; else _where="$(msg value_every_address)"; fi
  msg summary_listen "$_where"
  if [ "$STUB_ANSWER" = yes ]; then msg summary_resolved "$(msg summary_resolved_off)"
  else msg summary_resolved "$(msg summary_resolved_leave)"; fi
  if [ "$ADMIN" = create ]; then _admin="$(msg summary_admin_created "$ADMIN_USER")"
  else _admin="$(msg summary_admin_token)"; fi
  msg summary_admin "$_admin"
  msg summary_qlog "$RETENTION" "$(privacy_label "$PRIVACY")"
}

# The answers as a starter wayline.toml.
write_config() { # file
  {
    msg config_header_1
    msg config_header_2
    msg config_header_3
    echo "config_version = 1"
    if [ -n "$LISTEN_IP" ]; then
      for p in udp tcp; do
        printf '\n[[listen]]\nproto = "%s"\naddr = "%s"\n' "$p" "$(case "$LISTEN_IP" in *:*) printf '[%s]:53' "$LISTEN_IP" ;; *) printf '%s:53' "$LISTEN_IP" ;; esac)"
      done
    fi
    echo
    msg config_upstreams "$(upstream_label "$UPSTREAMS")"
    up() { # name url [tls name] [bootstrap servers, space-separated]
      printf '[[upstream]]\nname = "%s"\nurl = "%s"\n' "$1" "$2"
      if [ -n "${3:-}" ]; then printf 'tls_server_name = "%s"\n' "$3"; fi
      if [ -n "${4:-}" ]; then
        printf 'bootstrap = ['
        _sep=
        for _b in $4; do printf '%s"%s"' "$_sep" "$_b"; _sep=', '; done
        printf ']\n'
      fi
      echo
    }
    case "$UPSTREAMS" in
      1) up cloudflare "tls://1.1.1.1:853" cloudflare-dns.com; up quad9 "tls://9.9.9.9:853" dns.quad9.net; M='"cloudflare", "quad9"' ;;
      2) up cloudflare "tls://1.1.1.1:853" cloudflare-dns.com; up cloudflare-2 "tls://1.0.0.1:853" cloudflare-dns.com; M='"cloudflare", "cloudflare-2"' ;;
      3) up quad9 "tls://9.9.9.9:853" dns.quad9.net; up quad9-2 "tls://149.112.112.112:853" dns.quad9.net; M='"quad9", "quad9-2"' ;;
      4) up google "tls://8.8.8.8:853" dns.google; up google-2 "tls://8.8.4.4:853" dns.google; M='"google", "google-2"' ;;
      5) up mullvad "tls://194.242.2.2:853" dns.mullvad.net; M='"mullvad"' ;;
      6) up adguard "tls://94.140.14.14:853" dns.adguard-dns.com; up adguard-2 "tls://94.140.15.15:853" dns.adguard-dns.com; M='"adguard", "adguard-2"' ;;
      7) up cloudflare "udp://1.1.1.1"; up quad9 "udp://9.9.9.9"; M='"cloudflare", "quad9"' ;;
      8) up mine "$CUSTOM_URL" "$CUSTOM_SNI"; M='"mine"' ;;
      # AliDNS's free service is documented as UDP and TCP only (presets/upstreams.toml), so it is plain DNS here.
      9) up alibaba "udp://223.5.5.5"; up alibaba-2 "udp://223.6.6.6"; up tencent "tls://dot.pub:853" "" 119.29.29.29; M='"alibaba", "alibaba-2", "tencent"' ;;
    esac
    case "$M" in *,*) S=fastest ;; *) S=failover ;; esac
    printf '[[upstream_group]]\nname = "default"\nmembers = [%s]\nstrategy = "%s"\n' "$M" "$S"
    HG="https://raw.githubusercontent.com/hagezi/dns-blocklists/main/adblock"
    if [ "$LISTS" != 0 ]; then
      for n in $LISTS; do
        echo
        msg config_list "$(list_label "$n")"
        case "$n" in
          1) printf '[[list]]\nname = "hagezi-pro"\nurl = "%s/pro.txt"\n' "$HG" ;;
          2) printf '[[list]]\nname = "hagezi-light"\nurl = "%s/light.txt"\n' "$HG" ;;
          3) printf '[[list]]\nname = "hagezi-pro-plus"\nurl = "%s/pro.plus.txt"\n' "$HG" ;;
          4) printf '[[list]]\nname = "hagezi-tif"\nurl = "%s/tif.txt"\n' "$HG" ;;
          5) printf '[[list]]\nname = "stevenblack"\nurl = "https://raw.githubusercontent.com/StevenBlack/hosts/master/hosts"\n' ;;
          6) printf '[[list]]\nname = "oisd-small"\nurl = "https://small.oisd.nl/"\n' ;;
        esac
      done
    fi
    echo
    msg config_qlog "$RETENTION" "$(privacy_label "$PRIVACY")"
    printf '[telemetry.qlog]\nretention_days = %s\n' "$RETENTION"
    if [ "$PRIVACY" != 0 ]; then printf 'privacy_level = %s\n' "$PRIVACY"; fi
  } > "$1"
}

GUIDED=no
if [ "$ASK" = yes ]; then
  msg welcome
  msg welcome_recommended
  msg welcome_walk
  choose ask_which 1 2
  if [ "$REPLY" = 2 ]; then
    GUIDED=yes
    guided
    summary
    if ! yes_no ask_install y; then
      msg nothing_installed
      exit 0
    fi
  fi
  DISABLE_STUB=$STUB_ANSWER
fi
if [ -n "$CONFIG_ONLY" ]; then
  if [ "$GUIDED" = yes ]; then write_config "$CONFIG_ONLY"
  else cp "$HERE/../compose/wayline.toml" "$CONFIG_ONLY"; fi
  msg wrote_config "$CONFIG_ONLY"
  exit 0
fi

case "$(uname -m)" in
  x86_64|amd64) ASSET=wayline-x86_64-linux ;;
  aarch64|arm64) ASSET=wayline-aarch64-linux ;;
  armv7l|armv8l) ASSET=wayline-armv7-linux ;;
  armv6l) die_msg err_armv6 ;;
  *) die_msg err_no_release_binary "$(uname -m)" ;;
esac

if [ -n "${WAYLINE_RELEASE_URL:-}" ]; then
  BASE="$WAYLINE_RELEASE_URL"
elif [ "$CHANNEL" = edge ]; then
  BASE="https://github.com/miguellzzz72-source/wayline/releases/download/edge"
else
  BASE="https://github.com/miguellzzz72-source/wayline/releases/latest/download"
fi

fetch() { # url dest
  if command -v curl >/dev/null; then curl -fsSL --retry 3 -o "$2" "$1"
  elif command -v wget >/dev/null; then wget -q -O "$2" "$1"
  else die_msg err_fetch_tool; fi
}

if ! command -v minisign >/dev/null; then
  say_msg say_installing_minisign
  if command -v apt-get >/dev/null; then apt-get install -y -qq minisign >/dev/null
  elif command -v dnf >/dev/null; then dnf install -y -q minisign
  elif command -v apk >/dev/null; then apk add -q minisign
  elif command -v pacman >/dev/null; then pacman -S --noconfirm --needed minisign >/dev/null
  fi
  command -v minisign >/dev/null || die_msg err_minisign
fi

# BEGIN update-units — REQ: OPS-014 (ADR-182). deploy/systemd/update-units-test.sh cuts this block
# out and runs it with configs of its own, so keep it self-contained (it needs only $PREFIX).
# The node's data directory, from its effective config (the binary prints it), or the default when
# the config names none. The root update service watches and writes only <data_dir>/update/, and
# the path goes into its units as written, so it must be plain: absolute, of letters, digits, `.`,
# `_`, `-` and `/`, without `.` or `..` parts. Fails (prints nothing) otherwise. (The character
# lists are spelled out, not ranges: what a range holds depends on the locale and the shell.)
update_data_dir() { # config
  _cfg="$("$PREFIX/bin/wayline" config check "$1" --no-env --print 2>/dev/null)" || return 1
  _dd="$(printf '%s\n' "$_cfg" | awk '
    /^\[node\]/ { on = 1; next }
    /^\[/ { on = 0; next }
    on && /^data_dir[ \t]*=/ { v = $0; sub(/^[^=]*=[ \t]*"/, "", v); sub(/".*$/, "", v); print v; exit }')" || return 1
  [ -n "$_dd" ] || _dd=/var/lib/wayline
  while [ "${#_dd}" -gt 1 ] && [ "${_dd%/}" != "$_dd" ]; do _dd="${_dd%/}"; done
  case "$_dd" in /?*) ;; *) return 1 ;; esac
  case "$_dd" in
    *[!abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789._/-]*) return 1 ;;
    */./*|*/../*|*/.|*/..|*//*) return 1 ;;
  esac
  printf '%s\n' "$_dd"
}

# The URL the root update service's health gate asks, from the node's effective [api] (as the
# install's own readiness wait below asks it): http://<address>:<port>/readyz?startup=1 at the
# listen address and port, a wildcard bind (0.0.0.0, [::]) asked at loopback. Prints nothing when
# the API is off ([api] enabled = false: then --cluster-updates is refused). Fails when the
# config can't be read or its listen address isn't a plain IP address and port.
update_health_url() { # config
  _cfg="$("$PREFIX/bin/wayline" config check "$1" --no-env --print 2>/dev/null)" || return 1
  _api="$(printf '%s\n' "$_cfg" | awk '
    /^\[api\]/ { on = 1; next }
    /^\[/ { on = 0; next }
    on && /^enabled[ \t]*=/ { v = $0; sub(/^[^=]*=[ \t]*/, "", v); sub(/[ \t]*$/, "", v); en = v }
    on && /^listen[ \t]*=/ { v = $0; sub(/^[^=]*=[ \t]*"/, "", v); sub(/".*$/, "", v); li = v }
    END { if (en == "") en = "true"; if (li == "") li = "0.0.0.0:8053"; print en " " li }')" || return 1
  _en="${_api%% *}"; _li="${_api#* }"
  case "$_en" in false) return 0 ;; true) ;; *) return 1 ;; esac
  _port="${_li##*:}"; _host="${_li%:*}"
  case "$_port" in ''|0*|*[!0123456789]*) return 1 ;; esac
  [ "${#_port}" -le 5 ] && [ "$_port" -le 65535 ] || return 1
  case "$_host" in
    0.0.0.0) _host=127.0.0.1 ;;
    '[::]') _host='[::1]' ;;
    \[*\])
      _in="${_host#?}"; _in="${_in%?}"
      case "$_in" in ''|*[!0123456789abcdefABCDEF:.]*) return 1 ;; esac ;;
    ''|*[!0123456789.]*) return 1 ;;
  esac
  printf 'http://%s:%s/readyz?startup=1\n' "$_host" "$_port"
}

# Whether the folder $1 (its links resolved) and every folder above it belong to root and can't be
# written by their group or others; prints the first that doesn't. The root update service runs
# and renames binaries only in such a place, and keeps its request spool only under one.
update_root_owned() { # dir
  _p="$(cd "$1" 2>/dev/null && pwd -P)" || { printf '%s\n' "$1"; return 1; }
  while :; do
    _st="$(stat -c '%u %a' "$_p" 2>/dev/null)" || { printf '%s\n' "$_p"; return 1; }
    _mode="${_st#* }"; _o="${_mode#"${_mode%?}"}"; _g="${_mode%?}"; _g="${_g#"${_g%?}"}"
    if [ "${_st%% *}" != 0 ]; then printf '%s\n' "$_p"; return 1; fi
    case "$_g$_o" in *[2367]*) printf '%s\n' "$_p"; return 1 ;; esac
    [ "$_p" != / ] || return 0
    _p="$(dirname "$_p")"
  done
}

# Why --cluster-updates can't be used with the binary in $PREFIX/bin, the data directory $1 and
# the health check's URL $2, or nothing: the binary's folder must be root's alone, the data
# directory not under /home or /root, in a folder root's alone (only its update/ folder is the
# node's to write), and the API on (its /readyz is how the update service sees a new build come up).
update_refusal() { # data-dir health-url
  _d="$PREFIX/bin"
  while [ ! -d "$_d" ]; do _d="$(dirname "$_d")"; done
  if _bad="$(update_root_owned "$_d")"; then :; else
    msg refusal_not_root_owned "$_bad"
    return 0
  fi
  if [ -z "$2" ]; then
    msg refusal_api_off
    return 0
  fi
  case "$1/" in /home/*|/root/*)
    msg refusal_data_home "$1"
    return 0 ;;
  esac
  if _bad="$(update_root_owned "$(dirname "$1")")"; then :; else
    msg refusal_parent_not_root "$_bad"
  fi
}

# Why --cluster-updates can't go on over the installed binary whose version line is $2, given the
# channel flag $1 (edge, stable, or empty), or nothing: a node running an edge build needs one of
# them (without --edge, a re-run installs the newest release: an older version, and the stable
# channel).
update_channel_refusal() { # flag version-line
  [ -z "$1" ] || return 0
  case "$2" in
    *-edge.*) msg refusal_edge "$2" ;;
  esac
}

# The two update units from the folder $1 into the folder $2, for the binary in $PREFIX/bin, the
# data directory $3, the node's update channel $4 (edge or stable), and the health gate's URL $5
# (empty only with the API off, which --cluster-updates refuses: the service then installs nothing).
render_update_units() { # from to data-dir channel health-url
  for _u in wayline-update.path wayline-update.service; do
    sed -e "s#/usr/local/bin#$PREFIX/bin#g" -e "s#/var/lib/wayline/update#$3/update#g" \
      -e "s#^Environment=WAYLINE_UPDATE_CHANNEL=.*#Environment=WAYLINE_UPDATE_CHANNEL=$4#" \
      -e "s#^Environment=WAYLINE_UPDATE_HEALTH_URL=.*#Environment=WAYLINE_UPDATE_HEALTH_URL=$5#" \
      "$1/$_u" > "$2/$_u" || return 1
  done
}
# END update-units

# REQ: OPS-014 (ADR-182) — --cluster-updates over an existing install is refused before anything
# is downloaded or changed when the binary's folder or the data directory isn't fit for a root
# service (a new install is checked below, once its config exists).
if [ "$CLUSTER_UPDATES" = yes ] && [ -x "$PREFIX/bin/wayline" ]; then
  WHY="$(update_channel_refusal "$CHANNEL_FLAG" "$("$PREFIX/bin/wayline" --version 2>/dev/null || true)")"
  [ -z "$WHY" ] || die_msg cluster_err_why "$WHY"
fi
if [ "$CLUSTER_UPDATES" = yes ] && [ -x "$PREFIX/bin/wayline" ] && [ -f /etc/wayline/wayline.toml ]; then
  DATA_DIR="$(update_data_dir /etc/wayline/wayline.toml)" \
    || die_msg cluster_err_datadir
  HEALTH_URL_NOW="$(update_health_url /etc/wayline/wayline.toml)" \
    || die_msg cluster_err_api
  WHY="$(update_refusal "$DATA_DIR" "$HEALTH_URL_NOW")"
  [ -z "$WHY" ] || die_msg cluster_err_why "$WHY"
fi

TMP="$(mktemp -d)"
trap 'rm -r "$TMP"' EXIT

say_msg say_downloading "$ASSET" "$CHANNEL" "$BASE"
fetch "$BASE/SHA256SUMS" "$TMP/SHA256SUMS" || {
  [ "$CHANNEL" = stable ] && [ -z "${WAYLINE_RELEASE_URL:-}" ] \
    && die_msg err_no_stable
  die_msg err_download_sums "$BASE/SHA256SUMS"
}
fetch "$BASE/SHA256SUMS.minisig" "$TMP/SHA256SUMS.minisig"
minisign -Vq -P "$PUBKEY" -m "$TMP/SHA256SUMS" -x "$TMP/SHA256SUMS.minisig" \
  || die_msg err_signature
fetch "$BASE/$ASSET" "$TMP/$ASSET"
want="$(awk -v a="$ASSET" '$2 == a || $2 == "*" a { print $1 }' "$TMP/SHA256SUMS")"
[ -n "$want" ] || die_msg err_no_checksum "$ASSET"
got="$(sha256sum "$TMP/$ASSET" | cut -d' ' -f1)"
[ "$want" = "$got" ] || die_msg err_checksum "$ASSET"
chmod 755 "$TMP/$ASSET"
"$TMP/$ASSET" --version >/dev/null || die_msg err_binary_runs
VERSION_LINE="$("$TMP/$ASSET" --version)"
say_msg say_verified "$VERSION_LINE"
# REQ: OPS-014 (ADR-182) — the node's update channel, written into its unit and its update
# service's: with --edge, edge (it stays on edge builds when the cluster gives it a release);
# otherwise the channel of the version installed.
if [ "$CHANNEL" = edge ]; then
  UPDATE_CHANNEL=edge; CHANNEL_FROM="$(msg channel_from_edge)"
else
  case "$VERSION_LINE" in *-edge.*) UPDATE_CHANNEL=edge ;; *) UPDATE_CHANNEL=stable ;; esac
  CHANNEL_FROM="$(msg channel_from_version)"
fi
say_msg say_update_channel "$UPDATE_CHANNEL" "$CHANNEL_FROM"

if ! id wayline >/dev/null 2>&1; then
  say_msg say_creating_user
  useradd --system --home-dir /var/lib/wayline --no-create-home --shell /usr/sbin/nologin wayline 2>/dev/null \
    || adduser --system --home /var/lib/wayline --no-create-home --shell /usr/sbin/nologin --group wayline
fi
getent group wayline >/dev/null || groupadd --system wayline

install -d -m 0755 "$PREFIX/bin"
install -m 0755 "$TMP/$ASSET" "$PREFIX/bin/wayline.new"
mv -f "$PREFIX/bin/wayline.new" "$PREFIX/bin/wayline"   # atomic swap

install -d -m 0750 -o root -g wayline /etc/wayline
if [ ! -f /etc/wayline/wayline.toml ]; then
  say_msg say_writing_config
  if [ "$GUIDED" = yes ]; then write_config "$TMP/wayline.toml"
  elif [ -f "$HERE/../compose/wayline.toml" ]; then cp "$HERE/../compose/wayline.toml" "$TMP/wayline.toml"
  else fetch "$REPO_RAW/deploy/compose/wayline.toml" "$TMP/wayline.toml"; fi
  install -m 0640 -o root -g wayline "$TMP/wayline.toml" /etc/wayline/wayline.toml
fi
"$PREFIX/bin/wayline" config check /etc/wayline/wayline.toml >/dev/null \
  || die_msg err_config_check

UNIT=/etc/systemd/system/wayline.service
if [ -f "$HERE/wayline.service" ]; then cp "$HERE/wayline.service" "$TMP/wayline.service"
else fetch "$REPO_RAW/deploy/systemd/wayline.service" "$TMP/wayline.service"; fi
sed -e "s#/usr/local/bin/wayline#$PREFIX/bin/wayline#" \
  -e "s#^Environment=WAYLINE_UPDATE_CHANNEL=.*#Environment=WAYLINE_UPDATE_CHANNEL=$UPDATE_CHANNEL#" \
  "$TMP/wayline.service" > "$UNIT"

# REQ: OPS-014 (ADR-182) — the root update service for versions the cluster asks for (off until
# enabled), written for this node's data directory, channel, and API address.
for u in wayline-update.path wayline-update.service; do
  if [ -f "$HERE/$u" ]; then cp "$HERE/$u" "$TMP/$u"
  else fetch "$REPO_RAW/deploy/systemd/$u" "$TMP/$u"; fi
done
HEALTH_KNOWN=no
UPDATE_HEALTH_URL=
if DATA_DIR="$(update_data_dir /etc/wayline/wayline.toml)" \
   && UPDATE_HEALTH_URL="$(update_health_url /etc/wayline/wayline.toml)"; then
  HEALTH_KNOWN=yes
  if [ "$CLUSTER_UPDATES" = yes ]; then
    WHY="$(update_refusal "$DATA_DIR" "$UPDATE_HEALTH_URL")"
    [ -z "$WHY" ] || die_msg cluster_err_why_plain "$WHY"
  fi
  render_update_units "$TMP" /etc/systemd/system "$DATA_DIR" "$UPDATE_CHANNEL" "$UPDATE_HEALTH_URL"
else
  systemctl disable --now wayline-update.path >/dev/null 2>&1 || true
  rm -f /etc/systemd/system/wayline-update.path /etc/systemd/system/wayline-update.service
  [ "$CLUSTER_UPDATES" = no ] \
    || die_msg cluster_err_needs
  say_msg say_updates_unavailable
fi
# The first admin, when chosen in the guided setup: its Argon2id hash goes to the service for
# its first start only (a root-only drop-in, removed once the service is up).
DROPIN=/etc/systemd/system/wayline.service.d/10-first-admin.conf
if [ "$ADMIN" = create ]; then
  hash="$(printf '%s\n' "$ADMIN_PASS" | "$PREFIX/bin/wayline" auth hash-password)" \
    || die_msg err_hash_admin
  install -d -m 0755 "$(dirname "$DROPIN")"
  ( umask 077; printf '[Service]\nEnvironment="WAYLINE_BOOTSTRAP_ADMIN_USER=%s"\nEnvironment="WAYLINE_BOOTSTRAP_ADMIN_PASSWORD_HASH=%s"\n' \
      "$ADMIN_USER" "$hash" > "$DROPIN" )
  ADMIN_PASS=
fi
systemctl daemon-reload

# BEGIN port53-wait — REQ: OPS-004. deploy/systemd/portwait-test.sh cuts this block out and runs
# it against a fake `ss`, so keep it self-contained (it needs only `say`, the msg catalog and
# $PREFIX; the test sets UI_LANG and sources the i18n block).
# After systemd-resolved's stub listener is turned off, the service must not start before port 53
# is free: a start that finds it held dies at its first bind, and systemd allows five starts per
# ten seconds.

# The addresses Wayline binds on port 53, one per line, each once, from the effective config
# (the binary prints it: a `[[listen]]` table per listener, with `addr = "host:port"`). `*` stands
# for every address: when the config can't be read or `awk` fails on it, or it has no `[[listen]]`
# (then the default is every address, port 53). Nothing when the config has listeners and none is
# on port 53.
port53_binds() { # config
  _cfg="$("$PREFIX/bin/wayline" config check "$1" --no-env --print 2>/dev/null)" || { echo '*'; return 0; }
  _addrs="$(printf '%s\n' "$_cfg" | awk '
    /^\[\[listen\]\]/ { on = 1; blocks++; next }
    /^\[/ { on = 0; next }
    on && /^addr[ \t]*=/ {
      v = $0; sub(/^[^=]*=[ \t]*"/, "", v); sub(/".*$/, "", v)
      if (v ~ /:53$/) { sub(/:53$/, "", v); gsub(/[][]/, "", v); if (!seen[v]++) print v }
    }
    END { if (!blocks) print "*" }')" || { echo '*'; return 0; }
  [ -z "$_addrs" ] || printf '%s\n' "$_addrs"
}

# The `ss -p` lines on stdin whose local address (the column numbered $2) overlaps one of the
# addresses in $1: the same address, or either side is a wildcard. Lines of the process numbered
# $3 (the wayline service's own, see port53_own_pid; 0 for none) are left out.
port53_filter() { # binds column own-pid
  awk -v binds="$(printf '%s' "$1" | tr '\n' ' ')" -v col="$2" -v own="${3:-0}" '
    function wild(a) { return a == "*" || a == "0.0.0.0" || a == "::" }
    BEGIN { nb = split(binds, b, " ") }
    NF == 0 { next }
    own != 0 && index($0, "pid=" own ",") { next }
    {
      a = $col; sub(/:[0-9]+$/, "", a); gsub(/[][]/, "", a); sub(/%.*$/, "", a)
      hit = wild(a)
      for (i = 1; i <= nb && !hit; i++) if (wild(b[i]) || b[i] == a) hit = 1
      if (hit) print
    }'
}

# The UDP and TCP sockets that listen on port 53, with their processes (we run as root); fails when
# `ss` can't list them.
port53_sockets() {
  ss -Hlunp 'sport = :53' 2>/dev/null && ss -Hltnp 'sport = :53' 2>/dev/null
}

# The process id of the wayline service (0: it isn't running, or systemd can't say). An upgrade
# re-run finds the old instance on port 53; its sockets are what the `restart` below replaces, so
# they are not what the wait is for. Only the service's own process: a stray `wayline run` is.
# Read again before every look, because the service can restart during the wait (a start that
# failed at its bind is retried every two seconds): its new process is still its own.
port53_own_pid() {
  _own="$(systemctl show -p MainPID wayline 2>/dev/null | sed -n 's/^MainPID=//p')"
  case "$_own" in ''|*[!0123456789]*) _own=0 ;; esac
  echo "$_own"
}

# Whether something other than the service holds port 53 on an address Wayline binds: looks at
# the `ss -p` lines in $_socks for the addresses in $_binds, leaving out the process $_own. Returns
# 0 when something does, 1 when nothing does, 2 when `awk` failed (nothing can be said).
port53_held() {
  _held="$(printf '%s\n' "$_socks" | port53_filter "$_binds" 4 "$_own")" || return 2
  [ -n "$_held" ]
}

# The clock the wait's deadline reads: hundredths of a second since boot, from /proc/uptime (it
# never steps; a Pi without a battery clock has its time set in the middle of an install); the wall
# clock's seconds times 100 where there is no usable /proc/uptime (then it can step, and only a
# deadline that passes early or late comes of it: the poll count still ends the wait).
port53_now() {
  _up=
  if [ -r /proc/uptime ]; then read -r _up _ < /proc/uptime || _up=; fi
  _whole="${_up%%.*}"
  _frac="${_up#*.}"; [ "$_frac" != "$_up" ] || _frac=
  _frac="${_frac}00"; _frac="${_frac%"${_frac#??}"}"       # exactly two digits
  case "$_whole" in ''|*[!0123456789]*) _whole= ;; esac
  case "$_frac" in *[!0123456789]*) _whole= ;; esac
  if [ -z "$_whole" ]; then _whole="$(date +%s 2>/dev/null)" || _whole=; _frac=00; fi
  case "$_whole" in ''|*[!0123456789]*) _whole=0 ;; esac
  while [ "${#_whole}" -gt 1 ] && [ "${_whole#0}" != "$_whole" ]; do _whole="${_whole#0}"; done
  echo $((_whole * 100 + ${_frac#0}))
}

# Waits until nothing else holds UDP or TCP port 53 on an address Wayline binds (the config's
# listeners; $1 is the config file), for up to $WAYLINE_PORT_WAIT seconds (whole seconds, 0 to
# 300; default 15) by the clock, and no more polls than the seconds allow at four a second (each
# look takes time of its own, longer on a slow machine). Returns 0 when the port is free, or can't
# be checked (no `ss`, or one or the other tool fails: it says so in one line, and carries on as an
# install always did); 1 when it is still held after the wait, after printing what holds it and
# the next step.
wait_for_port53() { # config
  command -v ss >/dev/null 2>&1 || { say_msg say_ss_missing; return 0; }
  _binds="$(port53_binds "$1")"
  [ -n "$_binds" ] || { say_msg say_no_listener; return 0; }
  _own="$(port53_own_pid)"
  _socks="$(port53_sockets)" || { say_msg say_ss_cant_list; return 0; }
  _rc=0; port53_held || _rc=$?
  case "$_rc" in
    1) return 0 ;;
    2) say_msg say_awk_cant_read; return 0 ;;
  esac
  # Plain decimal seconds. A leading zero is decimal, not octal: `08` in `$((...))` ends the shell.
  _limit="${WAYLINE_PORT_WAIT:-15}"
  while [ "${#_limit}" -gt 1 ] && [ "${_limit#0}" != "$_limit" ]; do _limit="${_limit#0}"; done
  case "$_limit" in ''|*[!0123456789]*) _limit= ;; esac
  if [ -z "$_limit" ] || [ "${#_limit}" -gt 3 ] || [ "$_limit" -gt 300 ]; then
    say_msg say_bad_port_wait "${WAYLINE_PORT_WAIT:-}"
    _limit=15
  fi
  if [ "$_limit" -gt 0 ]; then say_msg say_waiting_port "$_limit"; fi
  # A quarter-second step where `sleep` takes fractions, else a second: the limit holds either way.
  if sleep 0.1 2>/dev/null; then _step=0.25; _left=$((_limit * 4)); else _step=1; _left=$_limit; fi
  _end=$(( $(port53_now) + _limit * 100 ))
  while [ "$_left" -gt 0 ] && [ "$(port53_now)" -lt "$_end" ]; do
    sleep "$_step"
    _own="$(port53_own_pid)"
    _socks="$(port53_sockets)" || return 0
    _rc=0; port53_held || _rc=$?
    case "$_rc" in
      1) say_msg say_port_free; return 0 ;;
      2) say_msg say_awk_cant_read; return 0 ;;
    esac
    _left=$((_left - 1))
  done
  _own="$(port53_own_pid)"
  say_msg say_port_held "$_limit"
  ss -Hlunpt 'sport = :53' 2>/dev/null | port53_filter "$_binds" 5 "$_own" | sed 's/^/    /'
  say_msg say_starting_anyway
  return 1
}
# END port53-wait

# Whether the node answers where the update service's health gate asks (the API's own address;
# with the API off, systemd's word that it runs; without a known address, the default one). Here,
# after the port53-wait block, with the start it serves: portwait-test.sh runs this part of the
# script on its own (it sets what the script sets before it: HEALTH_KNOWN, UPDATE_HEALTH_URL,
# UPDATE_CHANNEL, CLUSTER_UPDATES).
node_ready() {
  if [ "$HEALTH_KNOWN" = no ]; then "$PREFIX/bin/wayline" health >/dev/null 2>&1
  elif [ -n "$UPDATE_HEALTH_URL" ]; then "$PREFIX/bin/wayline" health --url "$UPDATE_HEALTH_URL" >/dev/null 2>&1
  else systemctl is-active --quiet wayline; fi
}

# systemd-resolved's stub listener holds 127.0.0.53:53, which blocks binding 0.0.0.0:53.
if systemctl is-active --quiet systemd-resolved 2>/dev/null \
   && ! grep -qs '^DNSStubListener=no' /etc/systemd/resolved.conf /etc/systemd/resolved.conf.d/*.conf; then
  if [ "$DISABLE_STUB" = ask ] && [ -t 0 ]; then
    msgf ask_disable_stub
    stub_answer
  fi
  if [ "$DISABLE_STUB" = yes ]; then
    say_msg say_turning_off
    install -d /etc/systemd/resolved.conf.d
    # REQ: OPS-004 (T9.21) — what /etc/resolv.conf was, so --uninstall can put it back.
    if [ -L /etc/resolv.conf ]; then was="$(readlink /etc/resolv.conf)"
    elif [ -f /etc/resolv.conf ]; then cp -p /etc/resolv.conf "$RESOLV_BACKUP"; was=file
    else was=; fi
    printf '# Written by Wayline install.sh; install.sh --uninstall removes it.\n# resolv.conf was: %s\n[Resolve]\nDNSStubListener=no\nDNS=127.0.0.1\n' \
      "$was" > "$RESOLVED_DROPIN"
    ln -sf /run/systemd/resolve/resolv.conf /etc/resolv.conf
    systemctl restart systemd-resolved
    WAIT_PORT53=yes   # checked before the service starts, below
  else
    say_msg say_leaving_resolved
  fi
fi

if [ "$START" = yes ]; then
  # REQ: OPS-004 — port 53 must be free first (a just-restarted systemd-resolved may take a moment
  # to let go of it); if it isn't after the wait, the message says what holds it and the start is
  # tried anyway, so the health check below reports the rest.
  PORT_BUSY=no
  if [ "$WAIT_PORT53" = yes ]; then wait_for_port53 /etc/wayline/wayline.toml || PORT_BUSY=yes; fi
  # One start: `restart` starts a stopped service and swaps a running one onto the new binary.
  # (`enable --now` followed by `restart` started it twice within milliseconds: two of systemd's
  # five starts per ten seconds, and the first instance killed before it handled SIGTERM.)
  systemctl enable wayline >/dev/null 2>&1 || true
  systemctl restart wayline
  for _ in 1 2 3 4 5 6 7 8 9 10; do
    node_ready && break
    sleep 1
  done
  if [ -f "$DROPIN" ]; then rm -f "$DROPIN"; systemctl daemon-reload; fi
  if node_ready; then
    say_msg say_running
    # REQ: OPS-014 (ADR-182) — on only once the node answers where the update service's health
    # gate will ask (else every update would be rolled back).
    if [ "$CLUSTER_UPDATES" = yes ]; then
      systemctl enable --now wayline-update.path >/dev/null
      say_msg say_cluster_on "$UPDATE_CHANNEL" "$UPDATE_HEALTH_URL"
    fi
  else
    systemctl --no-pager status wayline | tail -n 15 || true
    if [ "$PORT_BUSY" = yes ]; then msg say_port_busy >&2; fi
    if [ "$CLUSTER_UPDATES" = yes ]; then
      systemctl disable --now wayline-update.path >/dev/null 2>&1 || true
      msg say_cluster_off "${UPDATE_HEALTH_URL:-$(msg val_the_node)}" >&2
    fi
    die_msg err_not_ready
  fi
  ip="$(hostname -I 2>/dev/null | cut -d' ' -f1)"
  _display_ip="${ip:-$(msg val_this_machine)}"
  _router_ip="${ip:-$(msg val_this_machine_plain)}"
  if [ "$ADMIN" = create ]; then first="$(msg footer_first_created "$ADMIN_USER")"
  else first="$(msg footer_first_token "$PREFIX/bin/wayline")"; fi
  if [ "$UPDATE_CHANNEL" = edge ]; then
    by_hand="$(msg self_update_edge)"; again="$(msg again_edge)"
  else
    by_hand="$(msg self_update_stable)"; again="$(msg again_stable)"
  fi
  echo
  msg footer_web "$_display_ip"
  msg footer_first "$first"
  msg footer_test "${ip:-127.0.0.1}"
  msg footer_updates "$by_hand"
  msg footer_updates_cluster "$again"
  msg footer_router "$_router_ip"
elif [ "$CLUSTER_UPDATES" = yes ]; then
  # REQ: OPS-014 (ADR-182) — not started (--no-start): on, with the check left to the admin.
  systemctl enable --now wayline-update.path >/dev/null
  say_msg say_updates_not_running "$UPDATE_CHANNEL" "$UPDATE_HEALTH_URL"
fi
