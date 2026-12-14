set -eu
export LC_ALL=C
case "${XDG_CURRENT_DESKTOP:-}" in
    *GNOME*|*gnome*|*Unity*|"") ;;
    *) printf '%s\n' 'This desktop does not use the GNOME system proxy'; exit 1 ;;
esac
schema=org.gnome.system.proxy
url=$TINYSHELL_PAC
get() { gsettings get "$schema" "$1"; }
set_key() { gsettings set "$schema" "$1" "$2"; }
old_mode=$(get mode)
old_url=$(get autoconfig-url)
restore() {
    if [ "$(get autoconfig-url)" = "'$url'" ]; then
        if [ "$(get mode)" = "'auto'" ]; then set_key mode "$old_mode"; fi
        set_key autoconfig-url "$old_url"
        [ "$(get autoconfig-url)" = "$old_url" ] || return 1
    fi
}
trap restore EXIT
set_key autoconfig-url "$url"
set_key mode "'auto'"
[ "$(get mode)" = "'auto'" ] && [ "$(get autoconfig-url)" = "'$url'" ] || exit 1
printf 'READY\n'
read -r _ || :
restore
trap - EXIT
printf 'DONE\n'
