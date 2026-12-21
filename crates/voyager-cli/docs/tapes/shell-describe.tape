Output crates/voyager-cli/docs/gifs/shell-describe.gif
Set Shell "bash"
Set FontFamily "GeistMono Nerd Font Mono"
Set FontSize 30
Set Width 2400
Set Height 960
Set Padding 32
Set Theme "Catppuccin Mocha"
Set TypingSpeed 30ms
Set Framerate 20
Hide
Type `export PATH="$(cd "$(dirname "$(command -v "${VOYAGER_BIN:-target/debug/voyager}")")" && pwd):$PATH" VOYAGER_PW=${VOYAGER_PW:-voyagerpass123} TMPDIR=target/gifs/tmp XDG_DATA_HOME=target/gifs/state/shell-describe; rm -rf $XDG_DATA_HOME; mkdir -p $TMPDIR $XDG_DATA_HOME target/gifs/out; clear`
Enter
Sleep 250ms
Show
Type "voyager shell --uri bolt://127.0.0.1:7687 --username neo4j --password-env VOYAGER_PW"
Enter
Sleep 2600ms
Ctrl+L
Sleep 300ms
Type ":describe P"
Sleep 1200ms
Tab
Sleep 900ms
Enter
Sleep 900ms
Enter
Sleep 2500ms
