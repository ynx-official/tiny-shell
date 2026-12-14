set -eu
export LC_ALL=C
net=/usr/sbin/networksetup
iface=$(/sbin/route -n get default | awk '/interface:/{print $2;exit}')
service=$("$net" -listnetworkserviceorder | awk -v i="$iface" '/^\([0-9]+\)/{s=$0;sub(/^\([0-9]+\) /,"",s)} index($0,"Device: " i ")"){print s;exit}')
[ -n "$service" ] || { echo 'No active network service'; exit 1; }
current() { "$net" -getautoproxyurl "$service"; }
before=$(current)
old_url=$(printf '%s\n' "$before" | sed -n 's/^URL: //p')
old_enabled=$(printf '%s\n' "$before" | sed -n 's/^Enabled: //p')
case "$old_enabled" in Yes|No) ;; *) exit 1;; esac
[ "$old_url" != "(null)" ] || old_url=""
restore() {
    current_url=$(current | sed -n 's/^URL: //p')
    if [ "$current_url" = "$TINYSHELL_PAC" ]; then
        current_enabled=$(current | sed -n 's/^Enabled: //p')
        "$net" -setautoproxyurl "$service" "$old_url" >/dev/null
        if [ "$old_enabled" = Yes ] && [ "$current_enabled" = Yes ]; then enabled=on; else enabled=off; fi
        "$net" -setautoproxystate "$service" "$enabled" >/dev/null
        restored=$(current)
        restored_url=$(printf '%s\n' "$restored" | sed -n 's/^URL: //p')
        [ "$restored_url" != "(null)" ] || restored_url=""
        [ "$restored_url" = "$old_url" ] || return 1
    fi
}
trap restore EXIT
"$net" -setautoproxyurl "$service" "$TINYSHELL_PAC" >/dev/null
"$net" -setautoproxystate "$service" on >/dev/null
after=$(current)
printf '%s\n' "$after" | grep -Fx "URL: $TINYSHELL_PAC" >/dev/null
printf '%s\n' "$after" | grep -Fx 'Enabled: Yes' >/dev/null
printf 'READY\n'
read -r _ || :
restore
trap - EXIT
printf 'DONE\n'
