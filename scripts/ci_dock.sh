set -ux
app="$PWD/target/bundle.noindex/Enoia EQ.app"; ./build_app.sh >/dev/null
open "$app"; sleep 6; pid=$(pgrep -x enoia-eq)
type() { lsappinfo info -only ApplicationType "$(lsappinfo find pid=$pid)"; }
type
osascript -e 'tell application "System Events" to tell process "Dock"
set e to first UI element of list 1 whose name is "Enoia EQ"
perform action "AXShowMenu" of e
delay 1
set n to name of every menu item of menu 1 of e
click menu item "Quit" of menu 1 of e
return n
end tell'
sleep 3; echo "after Dock quit:"; pgrep -x enoia-eq; type
osascript -e 'tell application "System Events" to return {visible, count of windows} of (first process whose unix id is '$pid')'
open "$app"; sleep 3; echo "after opening again:"; pgrep -x enoia-eq; type
osascript -e 'tell application "System Events" to return {visible, count of windows} of (first process whose unix id is '$pid')'
osascript -e 'tell application id "'"$(defaults read "$app/Contents/Info" CFBundleIdentifier)"'" to quit'; sleep 3; echo "after a normal quit:"; pgrep -x enoia-eq || echo gone
