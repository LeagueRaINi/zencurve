# Run by zencurve-data-check.service when /var/lib/zencurve is not mounted after boot:
# say so on the console (tty1, where zencurve-console would be; it does not start without
# the partition) and in the journal.
unit=var-lib-zencurve.mount
state=$(systemctl show "$unit" -p ActiveState -p Result --value | paste -sd /)
detail=$(journalctl -b -q --no-pager -o cat -n 1 -u "$unit" \
    -u 'dev-zencurve\x2ddata.device')
msg="zencurve: the data partition could not be mounted: $unit $state${detail:+ ($detail)}; the tuner cannot run. Re-flash the stick or check it in another PC."
echo "$msg"
printf '\033[2J\033[H%s\n' "$msg" >/dev/tty1
