#!/system/bin/sh
URL="http://127.0.0.1:18765"
echo "正在打开 OpenUUYC 管理页面: $URL"
am start -a android.intent.action.VIEW -d "$URL" >/dev/null 2>&1 || echo "请使用浏览器访问 $URL"
