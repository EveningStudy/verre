set -u
sw_vers | tr '\n' ' '; echo
W=$(mktemp -d); APP=/Applications/DockProbe.app
make() { # dir version
  mkdir -p "$1/Contents/MacOS"
  cat > "$1/Contents/Info.plist" <<P
<?xml version="1.0" encoding="UTF-8"?><plist version="1.0"><dict><key>CFBundleIdentifier</key><string>test.dock.probe</string><key>CFBundleName</key><string>DockProbe</string><key>CFBundleExecutable</key><string>probe</string><key>CFBundlePackageType</key><string>APPL</string><key>CFBundleVersion</key><string>$2</string><key>LSMinimumSystemVersion</key><string>11.0</string></dict></plist>
P
  cp "$W/probe" "$1/Contents/MacOS/probe"; codesign -fs - "$1" 2>/dev/null; }
cat > "$W/p.m" <<'M'
#import <Cocoa/Cocoa.h>
#include <spawn.h>
#include <sys/stat.h>
extern char **environ;
@interface D:NSObject<NSApplicationDelegate>@end
@implementation D
-(void)applicationDidFinishLaunching:(NSNotification*)n{
  NSWindow*w=[[NSWindow alloc]initWithContentRect:NSMakeRect(100,100,200,100) styleMask:NSWindowStyleMaskTitled backing:NSBackingStoreBuffered defer:NO];
  [w orderFrontRegardless];
  [NSTimer scheduledTimerWithTimeInterval:0.2 repeats:YES block:^(NSTimer*t){
    NSString*cmd=[NSString stringWithContentsOfFile:@"/tmp/dockprobe-cmd" encoding:NSUTF8StringEncoding error:nil];
    if(!cmd)return; unlink("/tmp/dockprobe-cmd");
    NSTask*k=[NSTask new]; k.launchPath=@"/bin/sh"; k.arguments=@[@"-c",cmd,@"sh",[NSString stringWithFormat:@"%d",getpid()]];
    [k launch]; if([cmd hasPrefix:@"#wait"]==NO)[k waitUntilExit]; exit(0);
  }];
}
@end
int main(){@autoreleasepool{NSApplication*a=[NSApplication sharedApplication];D*d=[D new];a.delegate=d;[a setActivationPolicy:NSApplicationActivationPolicyRegular];[a run];}}
M
clang -fobjc-arc -framework Cocoa "$W/p.m" -o "$W/probe" || exit 1
cat > "$W/swap.c" <<'C'
#include <stdio.h>
int main(int c,char**v){return renamex_np(v[1],v[2],RENAME_SWAP);}
C
clang "$W/swap.c" -o "$W/swap"
tiles() { osascript -e 'tell application "System Events" to tell process "Dock" to get {name, value of attribute "AXIsApplicationRunning"} of (UI elements of list 1 whose name is "DockProbe")' 2>&1; }
run() { # label command
  pkill -x probe; sleep 1; rm -rf "$APP"; make "$APP" 1
  defaults delete com.apple.dock persistent-apps 2>/dev/null
  defaults write com.apple.dock persistent-apps -array "<dict><key>tile-data</key><dict><key>file-data</key><dict><key>_CFURLString</key><string>file://$APP/</string><key>_CFURLStringType</key><integer>15</integer></dict></dict><key>tile-type</key><string>file-tile</string></dict>"
  defaults write com.apple.dock show-recents -bool false; killall Dock; sleep 5
  echo "== $1"; echo "pinned: $(tiles)"
  open "$APP"; sleep 4; echo "running: $(tiles)"
  rm -rf "$W/new"; make "$W/new" 2; "$W/swap" "$APP" "$W/new"; echo "swap $?"; rm -rf "$W/new"; touch "$APP"
  printf '%s' "$2" > /tmp/dockprobe-cmd; sleep 6
  echo "after: $(tiles) processes=$(pgrep -x probe | wc -l | tr -d ' ')"; }
run "open -n after exit" "#wait
pid=\$1; i=0; while [ \$i -lt 300 ] && kill -0 \$pid 2>/dev/null; do sleep 0.1; i=\$((i+1)); done; exec /usr/bin/open -n -g $APP"
run "open without -n after exit" "#wait
pid=\$1; i=0; while [ \$i -lt 300 ] && kill -0 \$pid 2>/dev/null; do sleep 0.1; i=\$((i+1)); done; exec /usr/bin/open -g $APP"
run "tauri: open -n while old runs" "/usr/bin/open -n -g $APP"
pkill -x probe; rm -rf "$APP" "$W"
