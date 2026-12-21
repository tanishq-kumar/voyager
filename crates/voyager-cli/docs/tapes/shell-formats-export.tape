Output crates/voyager-cli/docs/gifs/shell-formats-export.gif
Set Shell "bash"
Set FontFamily "GeistMono Nerd Font Mono"
Set FontSize 30
Set Width 2400
Set Height 1040
Set Padding 32
Set Theme "Catppuccin Mocha"
Set TypingSpeed 20ms
Set Framerate 15
Hide
Type `export PATH="$(cd "$(dirname "$(command -v "${VOYAGER_BIN:-target/debug/voyager}")")" && pwd):$PATH" VOYAGER_PW=${VOYAGER_PW:-voyagerpass123} TMPDIR=target/gifs/tmp XDG_DATA_HOME=target/gifs/state/shell-formats-export; rm -rf $XDG_DATA_HOME; mkdir -p $TMPDIR $XDG_DATA_HOME target/gifs/out; clear`
Enter
Sleep 250ms
Show
Type "voyager shell --uri bolt://127.0.0.1:7687 --username neo4j --password-env VOYAGER_PW"
Enter
Sleep 2600ms
Ctrl+L
Sleep 300ms
Type ":limit 2"
Enter
Sleep 800ms
Type ":format json"
Enter
Sleep 900ms
Type "MATCH (p:Person) RETURN p.name, p.age ORDER BY p.age;"
Escape
Sleep 200ms
Enter
Sleep 2200ms
Type ":export target/gifs/out/shell_export.json"
Enter
Sleep 1300ms
Type ":format csv"
Enter
Sleep 900ms
Type "MATCH (p:Person) RETURN p.name, p.age ORDER BY p.age;"
Escape
Sleep 200ms
Enter
Sleep 2200ms
