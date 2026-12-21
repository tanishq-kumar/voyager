Output crates/voyager-cli/docs/gifs/shell-multiline.gif
Set Shell "bash"
Set FontFamily "GeistMono Nerd Font Mono"
Set FontSize 30
Set Width 2400
Set Height 1240
Set Padding 32
Set Theme "Catppuccin Mocha"
Set TypingSpeed 30ms
Set Framerate 20
Hide
Type `export PATH="$(cd "$(dirname "$(command -v "${VOYAGER_BIN:-target/debug/voyager}")")" && pwd):$PATH" VOYAGER_PW=${VOYAGER_PW:-voyagerpass123} TMPDIR=target/gifs/tmp XDG_DATA_HOME=target/gifs/state/shell-multiline; rm -rf $XDG_DATA_HOME; mkdir -p $TMPDIR $XDG_DATA_HOME target/gifs/out; clear`
Enter
Sleep 250ms
Show
Type "voyager shell --uri bolt://127.0.0.1:7687 --username neo4j --password-env VOYAGER_PW"
Enter
Sleep 2600ms
Ctrl+L
Sleep 300ms
Type "MATCH (a:Person)-[r:KNOWS]->(b:Person)"
Enter
Sleep 700ms
Type "WHERE a.age < 40"
Enter
Sleep 700ms
Type "RETURN a.name, r.since, b.name"
Sleep 900ms
Up
Sleep 700ms
Backspace 2
Type "60"
Sleep 800ms
Down
Ctrl+E
Type ";"
Enter
Sleep 2200ms
