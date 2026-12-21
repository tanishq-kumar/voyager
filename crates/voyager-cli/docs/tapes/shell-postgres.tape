Output crates/voyager-cli/docs/gifs/shell-postgres.gif
Set Shell "bash"
Set FontFamily "GeistMono Nerd Font Mono"
Set FontSize 30
Set Width 2400
Set Height 1360
Set Padding 32
Set Theme "Catppuccin Mocha"
Set TypingSpeed 20ms
Set Framerate 20
Hide
Type `export PATH="$(cd "$(dirname "$(command -v "${VOYAGER_BIN:-target/debug/voyager}")")" && pwd):$PATH" VOYAGER_PW=${VOYAGER_PW:-voyagerpass123} TMPDIR=target/gifs/tmp XDG_DATA_HOME=target/gifs/state/shell-postgres; rm -rf $XDG_DATA_HOME; mkdir -p $TMPDIR $XDG_DATA_HOME target/gifs/out; clear`
Enter
Sleep 250ms
Show
Type "voyager shell --uri 'postgresql://postgres@127.0.0.1:5456/voyager_graph?graph=demo' --password-env VOYAGER_PW"
Enter
Sleep 3500ms
Type `SELECT * FROM GRAPH_TABLE (demo MATCH (p IS "Person") COLUMNS (p.name AS name, p.age AS age, p.bio AS bio)) ORDER BY age LIMIT 4;`
Sleep 200ms
Enter
Sleep 2800ms
