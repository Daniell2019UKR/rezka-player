#!/usr/bin/env bash
set -euo pipefail

app=ua.goida.rezkaplayer
adb install "$1"
adb shell cmd package resolve-activity --brief -a android.intent.action.MAIN -c android.intent.category.LEANBACK_LAUNCHER -p "$app" |
  grep -F "$app/.MainActivity"
adb shell am start -W -a android.intent.action.MAIN -c android.intent.category.LEANBACK_LAUNCHER -n "$app/.MainActivity"

read_screen() {
  adb shell uiautomator dump /sdcard/rezka-tv.xml
  adb exec-out cat /sdcard/rezka-tv.xml > rezka-tv.xml
}

assert_focus() {
  python3 - "$1" <<'PY'
import sys
import xml.etree.ElementTree as ET

nodes = list(ET.parse("rezka-tv.xml").iter("node"))
focused = [node for node in nodes if node.get("focused") == "true"]
assert any(sys.argv[1] in ET.tostring(node, encoding="unicode") for node in focused), [
    (node.get("text"), node.get("resource-id"), node.get("bounds")) for node in focused
]
PY
}

read_screen
assert_focus "Настройки"
adb shell input keyevent KEYCODE_DPAD_UP
read_screen
assert_focus "YouTube"
adb shell input keyevent KEYCODE_DPAD_CENTER
read_screen
grep -q 'Название или ссылка YouTube' rezka-tv.xml
adb exec-out screencap -p > rezka-tv-nav.png
adb shell input keyevent KEYCODE_DPAD_RIGHT
read_screen
assert_focus "Название или ссылка YouTube"
adb exec-out screencap -p > rezka-tv-search.png
adb shell input keyevent KEYCODE_DPAD_CENTER
adb shell input text Big%sBuck%sBunny
read_screen
grep -q 'Big Buck Bunny' rezka-tv.xml

adb shell am force-stop "$app"
printf '%s\n' '<map><string name="server">https://127.0.0.1:1</string><string name="token">00000000000000000000000000000000</string></map>' |
  adb shell -T "run-as $app sh -c 'mkdir -p shared_prefs && cat > shared_prefs/player.xml'"
adb shell am start -W -a android.intent.action.SEND -t text/plain --es android.intent.extra.TEXT https://youtu.be/aqz-KE-bpKQ -n "$app/.MainActivity"
read_screen
if grep -q 'Подключить сервер' rezka-tv.xml; then exit 1; fi
adb shell input keyevent KEYCODE_DPAD_RIGHT
read_screen
grep -q 'exo_progress' rezka-tv.xml
adb exec-out screencap -p > rezka-tv-player.png
adb shell input keyevent KEYCODE_BACK
read_screen
grep -q 'Смотреть через сервер' rezka-tv.xml
