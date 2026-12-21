Output crates/voyager-cli/docs/gifs/exec-table.gif
Set Shell "bash"
Set FontFamily "GeistMono Nerd Font Mono"
Set FontSize 15
Set Width 1200
Set Height 480
Set Padding 16
Set Theme "Catppuccin Mocha"
Set TypingSpeed 20ms
Set Framerate 20
Hide
Type `export PATH="$(cd "$(dirname "$(command -v "${VOYAGER_BIN:-target/debug/voyager}")")" && pwd):$PATH" VOYAGER_PW=${VOYAGER_PW:-voyagerpass123} TMPDIR=target/gifs/tmp XDG_DATA_HOME=target/gifs/state/exec-table; rm -rf $XDG_DATA_HOME; mkdir -p $TMPDIR $XDG_DATA_HOME target/gifs/out; clear`
Enter
Sleep 250ms
Show
Type `voyager exec --uri bolt://127.0.0.1:7687 --username neo4j --password-env VOYAGER_PW "MATCH (p:Person) RETURN p.name, p.age, p.active, p.score, p.joined ORDER BY p.age"`
Enter
Sleep 2500ms
