Output crates/voyager-cli/docs/gifs/shell-params.gif
Set Shell "bash"
Set FontFamily "GeistMono Nerd Font Mono"
Set FontSize 30
Set Width 2400
Set Height 1200
Set Padding 32
Set Theme "Catppuccin Mocha"
Set TypingSpeed 30ms
Set Framerate 20
Hide
Type `export PATH="$(cd "$(dirname "$(command -v "${VOYAGER_BIN:-target/debug/voyager}")")" && pwd):$PATH" VOYAGER_PW=${VOYAGER_PW:-voyagerpass123} TMPDIR=target/gifs/tmp XDG_DATA_HOME=target/gifs/state/shell-params; rm -rf $XDG_DATA_HOME; mkdir -p $TMPDIR $XDG_DATA_HOME target/gifs/out; clear`
Enter
Sleep 250ms
Show
Type "voyager shell --uri bolt://127.0.0.1:7687 --username neo4j --password-env VOYAGER_PW"
Enter
Sleep 2600ms
Ctrl+L
Sleep 300ms
Type `:params {"min_age": 40}`
Enter
Sleep 900ms
Type ":params"
Enter
Sleep 900ms
Type "MATCH (p:Person) WHERE p.age >= $min_age RETURN p.name, p.age ORDER BY p.age;"
Escape
Sleep 200ms
Enter
Sleep 2200ms
Type ":params clear"
Enter
Sleep 1200ms
