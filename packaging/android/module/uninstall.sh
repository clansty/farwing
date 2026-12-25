#!/system/bin/sh
pkill -f openuuyc-android 2>/dev/null || true
pkill -f openuuyc_agent 2>/dev/null || true
if [ -w /sys/power/wake_unlock ]; then
  echo openuuyc_host > /sys/power/wake_unlock 2>/dev/null || true
fi
if [ -f /data/adb/openuuyc/.orig_screen_timeout ]; then
  ORIG="$(cat /data/adb/openuuyc/.orig_screen_timeout)"
  case "$ORIG" in
    ''|*[!0-9]*) ;;
    *) settings put system screen_off_timeout "$ORIG" 2>/dev/null || true ;;
  esac
  rm -f /data/adb/openuuyc/.orig_screen_timeout
fi
