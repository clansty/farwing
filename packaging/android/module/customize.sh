#!/system/bin/sh
ui_print "- 安装 OpenUUYC Android Host"

if [ "$ARCH" != "arm64" ]; then
  abort "! 当前仅支持 arm64-v8a 设备（检测到: $ARCH）"
fi

set_perm_recursive "$MODPATH" 0 0 0755 0644
set_perm "$MODPATH/bin/openuuyc-android" 0 0 0755
set_perm "$MODPATH/bin/capture-agent.dex" 0 2000 0644
set_perm "$MODPATH/service.sh" 0 0 0755
set_perm "$MODPATH/action.sh" 0 0 0755
set_perm "$MODPATH/uninstall.sh" 0 0 0755

mkdir -p /data/adb/openuuyc/openuuyc/secrets
chmod 700 /data/adb/openuuyc/openuuyc /data/adb/openuuyc/openuuyc/secrets
ui_print "- 安装完成，重启后自动运行；可通过 KSU WebUI 或模块操作按钮打开管理页"
