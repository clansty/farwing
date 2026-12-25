#!/system/bin/sh
MODDIR=${0%/*}
BIN="$MODDIR/bin/openuuyc-android"
DEX="$MODDIR/bin/capture-agent.dex"
DATA_DIR="/data/adb/openuuyc"
LOG_FILE="$DATA_DIR/daemon.log"

mkdir -p "$DATA_DIR"
chmod 700 "$DATA_DIR"

# 等待系统启动完成
until [ "$(getprop sys.boot_completed)" = "1" ]; do
  sleep 2
done

# 再等网络基础就绪
sleep 5

export OPENUUYC_DATA_DIR="$DATA_DIR"
export OPENUUYC_AGENT_DEX="$DEX"
export OPENUUYC_WEBUI_ADDR="127.0.0.1:18765"

# 守护循环：崩溃后 3 秒自动重启，并设置低 oom_score_adj 防止 LMK 误杀
(
  while [ ! -f "$MODDIR/disable" ] && [ ! -f "$MODDIR/remove" ]; do
    "$BIN" >>"$LOG_FILE" 2>&1 &
    PID=$!
    sleep 1
    if [ -w "/proc/$PID/oom_score_adj" ]; then
      echo -900 > "/proc/$PID/oom_score_adj" 2>/dev/null || true
    fi
    wait "$PID"
    sleep 3
  done
) </dev/null >/dev/null 2>&1 &
