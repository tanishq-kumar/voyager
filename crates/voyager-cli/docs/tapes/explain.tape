Output crates/voyager-cli/docs/gifs/explain.gif
Set Shell "bash"
Set FontFamily "GeistMono Nerd Font Mono"
Set FontSize 15
Set Width 1200
Set Height 700
Set Padding 16
Set Theme "Catppuccin Mocha"
Set TypingSpeed 20ms
Set Framerate 20
Hide
Type `export PATH="$(cd "$(dirname "$(command -v "${VOYAGER_BIN:-target/debug/voyager}")")" && pwd):$PATH" VOYAGER_PW=${VOYAGER_PW:-voyagerpass123} TMPDIR=target/gifs/tmp XDG_DATA_HOME=target/gifs/state/explain; rm -rf $XDG_DATA_HOME; mkdir -p $TMPDIR $XDG_DATA_HOME target/gifs/out; clear`
Enter
Sleep 250ms
Show
Type `voyager explain --uri bolt://127.0.0.1:7687 --username neo4j --password-env VOYAGER_PW "MATCH (p:Person) WHERE p.age > 40 RETURN p.name"`
Enter
Sleep 2200ms
Type `voyager explain --analyze --uri bolt://127.0.0.1:7687 --username neo4j --password-env VOYAGER_PW "MATCH (p:Person) WHERE p.age > 40 RETURN p.name"`
Enter
Sleep 2500ms
