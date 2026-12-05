#!/bin/sh
# Read-only B31/CN firmware compatibility probe for ZTE U60 Pro (MU5250).
# Makes ZERO modifications to the device. Run directly on the router (root shell / UFI-TOOLS),
# or from Mac via:
#   ssh -p 2222 root@192.168.0.1 'sh -s' < scripts/u60/probe_b31.sh
#   adb shell 'sh -s' < scripts/u60/probe_b31.sh
set -u
export PATH=/usr/sbin:/usr/bin:/sbin:/bin:$PATH

section() { printf '\n=== %s ===\n' "$1"; }

section "1. Firmware & Hardware"
echo "uname: $(uname -a)"
echo "integrate_version: $(uci -q get zwrt_common_info.common_config.integrate_version)"
echo "wa_inner_version:  $(uci -q get zwrt_common_info.common_config.wa_inner_version)"
echo "hardware_version:  $(uci -q get zwrt_common_info.common_config.hardware_version)"
echo "support_dual_sim:  $(uci -q get zwrt_common_info.common_config.support_dual_sim 2>/dev/null || true)"
df -h / /data /tmp 2>/dev/null

section "2. Daemon Sync Barrier (zte_topsw_daemon.conf)"
grep -nE '^#?sync' /etc/config/zte_topsw_daemon.conf 2>/dev/null || echo "(not found)"
echo "--- sync status ---"
ubus call zwrt_topsw_daemon.sync get_sync_info '{}' 2>&1 || true
echo "--- overlay whiteouts ---"
ls -la /zteoverlay/etc-upper_a/rc.d/ 2>/dev/null | grep '^c' || echo "(none)"

section "3. Cloud / FOTA / Reboot Services"
for s in zte_dm zte_topsw_fota_result zte_smart_manage zte_topsw_get_brand scp_agent zte_cutoff_protect; do
    if [ -x "/etc/init.d/$s" ]; then
        enabled=$(ls /etc/rc.d/S*"$s" 2>/dev/null | head -1)
        printf '  %-24s init=yes  rc.d=%s\n' "$s" "${enabled:-disabled}"
    else
        printf '  %-24s init=no\n' "$s"
    fi
done
echo "reboot_schedule: $(uci -q show zwrt_zte_mc.reboot_schedule 2>/dev/null | tr '\n' ' ')"

section "4. SMS & Web Crypto (zwrt_web / zwrt_wms)"
ubus -v list zwrt_web 2>/dev/null | grep -E 'web_crt_get|web_http_enstr_set|web_login' || echo "(no matching zwrt_web methods)"
ubus -v list zwrt_wms 2>/dev/null | grep -E 'get_sms_data|send_sms|delete_sms' || echo "(no matching zwrt_wms methods)"
echo "--- sample SMS field shape (length/charset only, no content leaked) ---"
ubus call zwrt_wms zte_libwms_get_sms_data '{"page":0,"data_per_page":1,"mem_store":1,"tags":10,"order_by":"order by id desc"}' 2>/dev/null \
    | jsonfilter -e '@.messages[0].number' -e '@.messages[0].content' 2>/dev/null \
    | awk 'NR==1{print "number_len=" length($0) " all_hex=" ($0 ~ /^[0-9A-Fa-f]+$/ ? "yes" : "no")}
           NR==2{print "content_len=" length($0) " all_hex=" ($0 ~ /^[0-9A-Fa-f]+$/ ? "yes" : "no")}'

section "5. Wi-Fi Interfaces, hostapd & STA Stack"
iw dev 2>/dev/null | grep -E 'phy#|Interface|type|channel' || true
ls -la /data/vendor/wifi/hostapd 2>&1 || true
ls -la /sbin/wifi_sta_opt.sh 2>&1 || true
ubus -v list zwrt_wlan 2>/dev/null | grep -E 'sta_|reload' || true
for c in wpa_supplicant wpa_cli hostapd_cli udhcpc hexdump; do
    printf '  %-16s %s\n' "$c" "$(command -v "$c" 2>/dev/null || echo MISSING)"
done

section "6. Telephony, Voice ODU, AT Ports & QMI/QRTR"
ls -la /usr/bin/zte_route_hal_voice_test /dev/at_mdm* /dev/diag 2>&1 || true
for c in qrtr-lookup sqlite3 curl openssl; do
    printf '  %-16s %s\n' "$c" "$(command -v "$c" 2>/dev/null || echo MISSING)"
done
echo "usb_mode: $(ubus call zwrt_bsp.usb list '{}' 2>/dev/null | tr '\n' ' ')"
if [ -x /data/zte-agent ]; then
    echo "--- voice-unlock-status ---"
    /data/zte-agent voice-unlock-status 2>&1 || true
fi
echo "=== DONE ==="
