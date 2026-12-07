/// Converts a 0-based byte offset in `src` into 1-based `(line, column)` coordinates.
///
/// Line breaks recognize `\n`, `\r\n` (counted as a single break), and bare `\r`.
/// Column is measured in Unicode scalar values (`char`s) on the line.
/// Out-of-bounds offsets are clamped to `src.len()`, and mid-character offsets
/// are snapped backward to the nearest UTF-8 character boundary so this function never panics.
pub fn byte_offset_to_line_col(src: &str, offset: usize) -> (usize, usize) {
    let mut clamped = offset.min(src.len());
    while clamped > 0 && !src.is_char_boundary(clamped) {
        clamped -= 1;
    }

    let bytes = &src.as_bytes()[..clamped];
    let mut line = 1usize;
    let mut line_start = 0usize;
    let mut i = 0usize;

    while i < bytes.len() {
        match bytes[i] {
            b'\n' => {
                line += 1;
                i += 1;
                line_start = i;
            }
            b'\r' => {
                line += 1;
                if bytes.get(i + 1) == Some(&b'\n') {
                    i += 2;
                } else {
                    i += 1;
                }
                line_start = i;
            }
            _ => {
                i += 1;
            }
        }
    }

    let col = src[line_start..clamped].chars().count() + 1;
    (line, col)
}
