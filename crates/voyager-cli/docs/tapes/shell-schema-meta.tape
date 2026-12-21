Output crates/voyager-cli/docs/gifs/shell-schema-meta.gif
Set Shell "bash"
Set FontFamily "GeistMono Nerd Font Mono"
Set FontSize 30
Set Width 2400
Set Height 1520
Set Padding 32
Set Theme "Catppuccin Mocha"
Set TypingSpeed 25ms
Set Framerate 20
Hide
Type `export PATH="$(cd "$(dirname "$(command -v "${VOYAGER_BIN:-target/debug/voyager}")")" && pwd):$PATH" VOYAGER_PW=${VOYAGER_PW:-voyagerpass123} TMPDIR=target/gifs/tmp XDG_DATA_HOME=target/gifs/state/shell-schema-meta; rm -rf $XDG_DATA_HOME; mkdir -p $TMPDIR $XDG_DATA_HOME target/gifs/out; clear`
Enter
Sleep 250ms
Show
Type "voyager shell --uri bolt://127.0.0.1:7688"
Enter
Sleep 2600ms
Ctrl+L
Sleep 300ms
Type ":labels"
Enter
Sleep 1200ms
Type ":rels"
Enter
Sleep 1200ms
Type ":indexes"
Enter
Sleep 1200ms
Type ":help"
Enter
Sleep 2500ms
