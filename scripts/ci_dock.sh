set -u
app="$PWD/target/bundle.noindex/Enoia EQ.app"; ./build_app.sh >/dev/null 2>&1; mkdir -p shots
open "$app"; sleep 7; pid=$(pgrep -x enoia-eq)
state() { echo "== $1: pid $(pgrep -x enoia-eq || echo none)"; lsappinfo info -only ApplicationType "$(lsappinfo find pid=$pid)"
  osascript -e 'tell application "System Events" to return {visible, name of windows} of (first process whose unix id is '$pid')'; screencapture -x shots/$1.png; }
osascript -e 'tell application "Finder" to set b to bounds of window of desktop
set w to item 3 of b
tell application "System Events" to click at {round (w * 501 / 900), round (w * 283 / 900)}
return b'
sleep 4; state start
osascript -e 'tell application "System Events" to tell process "Dock"
set e to first UI element of list 1 whose name is "Enoia EQ"
perform action "AXShowMenu" of e
repeat 20 times
delay 0.3
if exists menu 1 of e then exit repeat
end repeat
if exists menu 1 of e then
set n to name of every menu item of menu 1 of e
click menu item "Quit" of menu 1 of e
return n
end if
end tell
do shell script "screencapture -x shots/menu.png"
tell application "System Events"
key code 126
delay 0.3
key code 36
end tell
return "by keyboard"'
sleep 3; state dockquit
open "$app"; sleep 3; state reopened
osascript -e 'tell application id "local.enoia.eq" to quit'; sleep 3; pgrep -x enoia-eq || echo gone
