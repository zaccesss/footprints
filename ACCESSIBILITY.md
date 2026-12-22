# Accessibility

Footprints is a command-line tool with a small optional menu bar app. Its output is what people
read when something has gone wrong with their files, so it has to be clear without colour, at
any font size and through a screen reader.

## The promise

- **Words carry the meaning, never colour alone.** The `STATE` column says `reversible`,
  `not reversible`, `pending` or `undone` in words. Diff lines start with `+` or `-`. Refusals
  start with `footprints: refused:` and errors with `footprints: error:`.
- **Colour is optional.** Colour is used on a terminal. Elsewhere it is used only when
  `CLICOLOR_FORCE` asks for it. `NO_COLOR` set to any non-empty value (see
  [no-color.org](https://no-color.org)) and the `--no-color` flag on every command always turn it
  off. `TERM=dumb` turns it off unless `CLICOLOR_FORCE` is set. Piped and redirected output never
  has escape codes unless `CLICOLOR_FORCE` asks for them.
- **Plain characters only.** Tables are aligned with spaces. There are no box-drawing characters,
  emoji, spinners or progress bars, so a braille display or a screen reader's line mode reads each
  row in order.
- **Nothing moves.** No output animates or redraws itself. The only question any command asks
  is the `[y/N]` of `footprints install` before it writes. It is answered with a typed line and
  `--yes` skips it.
- **Machine-readable output.** `log`, `show`, `undo`, `prune`, `import` and `budget` take `--json`
  for anyone who prefers their own viewer or a script.
- **Nothing is removed without a plain warning.** `footprints prune` prints what it would remove
  as sentences and one aligned table. It changes nothing until it is run again with `--yes`.

## Colours used

Footprints uses only the 16 standard ANSI colours, so the terminal's own theme decides the actual
shade and contrast.

| Where | Colour | Also shown by |
| --- | --- | --- |
| Table headers and diff file names | Bold | Position at the top |
| Added diff lines | Green | A leading `+` |
| Removed diff lines | Red | A leading `-` |
| Diff hunk headers | Cyan | A leading `@@` |
| `not reversible` in the log | Yellow | The words themselves |

> [!WARNING]
> Red and green diff lines can look alike with some colour vision types. The `+` and `-` markers
> always carry the meaning. Set `NO_COLOR=1` if the colours get in the way.

## Known limits

- Long commands are clipped to 72 characters in `footprints log`, ending with `...`. The full
  command is in `footprints show <id>`.
- Paths in the log are relative to the current directory where possible. A long absolute path can
  still wrap on a narrow terminal.
- Times are shown in the machine's local time zone as `YYYY-MM-DD HH:MM:SS`.

## The menu bar app

- The window uses the system's own colours (`Canvas` and `CanvasText`), so it follows light, dark
  and increased contrast settings without a theme of its own.
- Each entry writes its state in words (`State: can be undone`). A solid or dashed left rule is a
  second signal beside the words, never the only one.
- Every button is at least 44 by 44 pixels, has a visible focus ring and says what it acts on to a
  screen reader (`Undo #12, file write of /path/to/file`).
- The result of an undo, a conflict included, is announced through a polite live region.
- Nothing in the window animates. Motion is turned off under `prefers-reduced-motion` in case a
  later change adds any.
- The menu bar icon is a template image, so macOS draws it in the menu bar's own colour. Windows
  and Linux draw a tray icon as it is, so there the mark has dark steps and an accent ring
  inside a light halo. The steps read on a light taskbar or panel and the halo on a dark one.
- On Windows the icon's tooltip, "Footprints", is the name Narrator reads for it. On Linux,
  AppIndicator gives the icon no name of its own, so a screen reader announces the menu items
  "Show today's changes" and "Quit Footprints".
- Every control in the window is a real button reached with `Tab` and pressed with `Space` or
  `Enter`, on all three platforms.

## The mark

The Footprints mark is two filled steps and a hollow one in a diagonal trail. The hollow step is
the one that can be taken back. Its shape carries the meaning, so it still reads in one colour.
`assets/footprints-mono.svg` uses the text colour only.

| Part | Light mode | Dark mode |
| --- | --- | --- |
| Ink (`#111111` on white, `#F2F2F2` on `#0D1117`) | 18.88:1 | 16.90:1 |
| Accent ring (`#00756E` on white, `#3CCFBF` on `#0D1117`) | 5.57:1 | 9.80:1 |

Every ratio is above the 3:1 that WCAG asks of graphics and the 4.5:1 it asks of text. Each SVG
has `role="img"` and an `aria-label`. The README header names the mark as "Footprints" in its
alternative text.

Many of these choices are preferences. Open an issue or a pull request if a change would help
others.

## The shared statement

> [!NOTE]
> The shared accessibility statement is in
> [zaccesss/accessibility](https://github.com/zaccesss/accessibility) and on
> [isaacadjei.me/accessibility](https://isaacadjei.me/accessibility). This file takes precedence
> where the two differ.
