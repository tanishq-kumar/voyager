Output crates/voyager-cli/docs/gifs/shell-compact-cells.gif
Set Shell "bash"
Set FontFamily "GeistMono Nerd Font Mono"
Set FontSize 30
Set Width 2400
Set Height 1240
Set Padding 32
Set Theme "Catppuccin Mocha"
Set TypingSpeed 25ms
Set Framerate 20
Hide
Type `export PATH="$(cd "$(dirname "$(command -v "${VOYAGER_BIN:-target/debug/voyager}")")" && pwd):$PATH" VOYAGER_PW=${VOYAGER_PW:-voyagerpass123} TMPDIR=target/gifs/tmp XDG_DATA_HOME=target/gifs/state/shell-compact-cells; rm -rf $XDG_DATA_HOME; mkdir -p $TMPDIR $XDG_DATA_HOME target/gifs/out; clear`
Enter
Sleep 250ms
Show
Type "voyager shell --uri bolt://127.0.0.1:7687 --username neo4j --password-env VOYAGER_PW"
Enter
Sleep 2600ms
Ctrl+L
Sleep 300ms
Type "MATCH (p:Person) RETURN p, p.tags, {role: p.role, age: p.age} ORDER BY p.age LIMIT 2;"
Escape
Sleep 200ms
Enter
Sleep 2200ms
Type "MATCH (p:Person) RETURN p.name, p.location ORDER BY p.age LIMIT 3;"
Escape
Sleep 200ms
Enter
Sleep 2200ms
Type "MATCH path = (a:Path)-[:STEP*3]->(b) RETURN path;"
Escape
Sleep 200ms
Enter
Sleep 2200ms
