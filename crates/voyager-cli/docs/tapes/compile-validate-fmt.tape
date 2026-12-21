Output crates/voyager-cli/docs/gifs/compile-validate-fmt.gif
Set Shell "bash"
Set FontFamily "GeistMono Nerd Font Mono"
Set FontSize 30
Set Width 2400
Set Height 1520
Set Padding 32
Set Theme "Catppuccin Mocha"
Set TypingSpeed 20ms
Set Framerate 20
Hide
Type `export PATH="$(cd "$(dirname "$(command -v "${VOYAGER_BIN:-target/debug/voyager}")")" && pwd):$PATH" VOYAGER_PW=${VOYAGER_PW:-voyagerpass123} TMPDIR=target/gifs/tmp XDG_DATA_HOME=target/gifs/state/compile-validate-fmt; rm -rf $XDG_DATA_HOME; mkdir -p $TMPDIR $XDG_DATA_HOME target/gifs/out; clear`
Enter
Sleep 250ms
Show
Type "voyager validate crates/voyager-cli/docs/tapes/sample.spec.json && echo valid"
Enter
Sleep 1200ms
Type "voyager compile crates/voyager-cli/docs/tapes/sample.spec.json -d cypher,sql_pgq,age --graph-name demo"
Enter
Sleep 2200ms
Type "voyager errors INVALID_SPEC"
Enter
Sleep 2200ms
