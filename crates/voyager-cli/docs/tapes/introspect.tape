Output crates/voyager-cli/docs/gifs/introspect.gif
Set Shell "bash"
Set FontFamily "GeistMono Nerd Font Mono"
Set FontSize 30
Set Width 2400
Set Height 1440
Set Padding 32
Set Theme "Catppuccin Mocha"
Set TypingSpeed 20ms
Set Framerate 20
Hide
Type `export PATH="$(cd "$(dirname "$(command -v "${VOYAGER_BIN:-target/debug/voyager}")")" && pwd):$PATH" VOYAGER_PW=${VOYAGER_PW:-voyagerpass123} TMPDIR=target/gifs/tmp XDG_DATA_HOME=target/gifs/state/introspect; rm -rf $XDG_DATA_HOME; mkdir -p $TMPDIR $XDG_DATA_HOME target/gifs/out; clear`
Enter
Sleep 250ms
Show
Type "voyager introspect --uri bolt://127.0.0.1:7688"
Enter
Sleep 2500ms
Type "voyager introspect --uri 'postgresql://postgres@127.0.0.1:5456/voyager_graph?graph=demo' --password-env VOYAGER_PW"
Enter
Sleep 2800ms
