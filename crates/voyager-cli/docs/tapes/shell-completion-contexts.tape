Output crates/voyager-cli/docs/gifs/shell-completion-contexts.gif
Set Shell "bash"
Set FontFamily "GeistMono Nerd Font Mono"
Set FontSize 30
Set Width 2400
Set Height 1240
Set Padding 32
Set Theme "Catppuccin Mocha"
Set TypingSpeed 35ms
Set Framerate 20
Hide
Type `export PATH="$(cd "$(dirname "$(command -v "${VOYAGER_BIN:-target/debug/voyager}")")" && pwd):$PATH" VOYAGER_PW=${VOYAGER_PW:-voyagerpass123} TMPDIR=target/gifs/tmp XDG_DATA_HOME=target/gifs/state/shell-completion-contexts; rm -rf $XDG_DATA_HOME; mkdir -p $TMPDIR $XDG_DATA_HOME target/gifs/out; clear`
Enter
Sleep 250ms
Show
Type "voyager shell --uri bolt://127.0.0.1:7688"
Enter
Sleep 2600ms
Ctrl+L
Sleep 300ms
Type "MATCH (p:"
Sleep 1200ms
Ctrl+C
Sleep 300ms
Type "MATCH (p:Person)-[r:"
Sleep 1200ms
Ctrl+C
Sleep 300ms
Type `:params {"min_age": 40}`
Enter
Sleep 900ms
Type "MATCH (p:Person) WHERE p.age > $"
Sleep 1500ms
Ctrl+C
Sleep 500ms
