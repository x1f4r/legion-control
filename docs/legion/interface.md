# How the interface is drawn

Legion's interface is one set of HTML, CSS, and inline SVG shared across the phone app, tablet app,
desktop app, and browser door. Everything visual follows a small set of rules that can be checked
by measurement, not taste alone.

## The look

Legion looks the same on every system, so it brings its own typeface and draws its own controls.
It is quiet: a screen shows the thing it is about, and the chrome stays out of the way.

- **Colour means something.** The chrome is graphite and ink. Green (`--live`) is only for what is
  on or running, amber (`--warn`) for what needs a look, red (`--bad`) for what failed or destroys.
  A number, bar or dot in an ordinary state is ink. The accent is ink too, unless the person picks
  another in Appearance, and it marks the one primary action, focus and progress.
- **Space and tone separate things, not lines.** Lists lie on the page without a box or rules
  between rows. `.group` gives rows a shared tone where they need telling apart from their
  surroundings. Nothing sits in a box inside a box, and no side stripes mark a selection: a
  selected row is filled with `--selection`.
- **Say it once.** A control is named by its verb and not explained underneath. A sentence appears
  only where leaving it out would cost the person something: data loss, access given away, or a
  reason something cannot be done. A fact is shown in one place per screen. A chevron appears only
  where a row could be mistaken for one that does nothing.
- **One way to each action.** An action lives where its object is. Repeating it on another screen
  is a shortcut only Jump to may offer.
- **One primary button per screen or sheet**, and only where there is something to commit.
- **Type:** Instrument Sans with four sizes: title 26, heading 18, base 15, sub 13. Weight 400 for
  text, 500 for names, 600 for titles. Sentence case everywhere, never capitals. Figures that
  change use tabular digits. Commit Mono is for what a terminal would print: commands, output and
  code. Machine names, sizes and temperatures are not code.
- **Separate facts with space or a comma,** not with middle dots. Prefer one fact to three.
- **A control shows its edge.** The outline of a field, radio, checkbox or switch that is not chosen is
  `--control`, 3:1 on every ground. Lines that only decorate stay quieter.
- **A name that is cut keeps its end,** because that is where machines and files differ, and has its
  full text as `title`. The name of a machine, token or project has at most 64 characters: in lists,
  sentences and buttons it is never cut and takes the lines it needs. What a row is about comes
  before where it is, and the second goes below when both do not fit.
- **Radii step with size:** 8 for controls and rows, 12 for groups, 20 for sheets.
- **Motion answers the person.** Presses answer at once, sheets and menus take 220 ms or less, and
  nothing moves on its own except a live value. Under reduced motion nothing moves.
- **Waiting never jumps.** What is already known stays on screen while it refreshes. A first load
  holds the layout the content will take, and says so in words only after 400 ms. What changes
  something never goes by an answer from an earlier visit: it reads again first, or waits.
- **Nothing ends unsaid.** A sheet whose machine takes long can be closed. Until the answer is there
  the edge of the window says what goes on, and then what did not work and why.
- **Every state is drawn:** loading, empty, one item, thousands, a name of 200 characters, off,
  waking, unreachable, stale, not allowed, an older Legion, failed and retrying. An empty screen
  says what belongs there and offers the one action that fills it.

Styles live in `styles.css` (tokens, shell, shared controls) and one file per area in `css/`. Use
the tokens; a colour, size or duration written by hand is a mistake.

## Finding your way

- **Three places:** Machines, Files and Activity, with Settings beside them. The bar (phone) and the
  rail (wide window) show the same three everywhere, also inside a machine.
- **A low window** (a phone on its side, also with its keyboard up) keeps the content and its button
  in sight, and the chrome gives way: lines that stand below each other stand side by side, and the
  bar is left out where a machine has something at the bottom, such as the command line. The rules
  ask for the height of `shell`, because a keyboard does not change that of the window.
- **A machine** has the same tabs on every size: Overview, Files, Command, Services, Projects and
  Activity. All are in sight, on two lines where one is too narrow. Power is a button in its
  header that opens a menu; `#/machines/<name>/power` opens it once the machine has answered. Its
  Files tab is the Files screen itself (`FilesView` with `inMachine`), open at that machine's home,
  so every menu, key and selection is the same in both.
- **Jump to** (Ctrl+K, Command+K on a Mac) finds machines, places, settings and actions by name,
  and single tools when Technical details is on. Entries come from `jumpIndex` in `lib/actions.js`.
  Only what this device may do is listed. `#/actions` shows the same index as a page.
- **Menus** come from `views/menu.js`: a popover beside its button, a sheet on a phone. Back closes
  them, and what was chosen runs after the menu's own history entry has gone.
- **A step inside a sheet** (`step` and `onBack` of `Sheet`) has a history entry of its own: Escape,
  Back and the arrow return to the first page with everything as chosen. Who keeps the entry of such a
  sheet itself makes it with `pushOver` and leaves it with `leaveEntry`, both from `lib/history.js`:
  the step goes along, and the next song below the sheet stays.
- **Scroll** is remembered per place (`scrollPlace` in `lib/route.js`).
- **The title bar** of a window that draws its own (`data-titlebar="overlay"`) keeps the top
  `--titlebar` clear at the left for the system's buttons. Headers and the rail carry
  `data-tauri-drag-region`.

## Icons

All icons live as `<symbol id="i-...">` definitions in `apps/ui/icons.js` on a `24 × 24` grid.

### Optical centring

Icons are centred by what the eye sees, not by their geometric bounding box:

- The measure is the **area-weighted centroid of the drawn ink** rendered at device pixel ratio 3
  inside a `24 × 24` box in a real `.btn.icon` hit target.
- Every icon sits within **0.35 px** of the target centre. A right-pointing triangle (`play`) has
  its weight toward its base, so its bounding box sits right of centre while its ink centroid sits
  on the cross; asymmetric strokes (`back`, `actions`, `music`, `doc`, `copy`, `volume`) are placed
  by their ink centroid the same way.
- **Ring-shaped icons** (`power`, `refresh`, `sync`, `skip-back-10`, `skip-fwd-10`) are the
  exception: the ring's own centre sits on the cross (within 0.35 px), and the `"10"` inside both
  skip icons sits on that same ring centre (within 0.5 px at device pixel ratios 1, 2, and 3).

### Optical size and keylines

Every icon keeps at least **2 px of padding** on every side of the `24 × 24` box and follows one
shared set of outer ink keylines so neighbours read as one family:

| Shape | Outer ink size on the 24 grid | Examples |
| --- | --- | --- |
| Square | 18 × 18 | `machines`, `grid`, `copy`, `fullscreen`, `exit-fullscreen` |
| Circle / ring | 20 across | `gear`, `power`, `refresh`, `sync`, `skip-back-10`, `skip-fwd-10`, `star` |
| Tall rectangle | 16 × 20 | `doc`, `actions`, `bin`, `music` |
| Wide rectangle | 20 × 16 | `video`, `image`, `files`, `archive`, `overview`, `activity`, `send`, `volume` |
| Chevrons | 18 along the long axis | `back`, `down` |

`more` is three filled dots of **2 px radius**, spaced **7 px centre to centre** along the
horizontal centre line (`cx = 5, 12, 19`, `cy = 12`), so it stays legible at a glance on every
screen.

### Weight and kinds

There is one stroke weight and two kinds of glyph:

- **Outline icons:** `1.75 px` stroke with round caps and round joins everywhere (navigation bar,
  toolbar icon buttons, list and grid thumbnails, action bars, and fallback cards). Each symbol
  carries the width itself, so a stylesheet neither sets nor changes it.
- **Solid glyphs:** filled (`fill: currentColor`, no outline) everywhere they appear —
  video player and music screen alike:
  - `play`: a filled triangle centred by ink;
  - `pause`: two filled bars, `4 px` wide and `14 px` tall, with a `4 px` gap;
  - `prev` and `next`: a filled triangle paired with a `2.5 px` bar;
  - `fast-forward`: two filled triangles;
  - `stop`: one filled square with rounded corners, for ending what runs.

### Player centre row

In the video player's centre transport row, icons are drawn larger so they read at arm's length:
skip-back and skip-forward sit at **28 px** inside **56 px** circles with bold `"10"` digits; play
and pause sit at **32 px** inside their main circle.

### Completeness

Every icon name requested by a view or helper must exist in `apps/ui/icons.js`. Unused symbols in
`apps/ui/icons.js` are tracked explicitly by tests so stale or mistyped names never go unnoticed.

## Buttons

### Press feedback

Every tappable control answers **within one frame** of the finger or pointer landing:

- **Motion:** scales to **0.97** immediately on `:active` (0 ms press latency) and returns smoothly
  over **120 ms** on release.
- **Surface step:** changes by a clear, theme-appropriate step while pressed:
  - primary buttons step toward the page, and danger buttons darken;
  - outline and quiet buttons fill with the raised surface step;
  - icon buttons show a **40 px round highlight** centred behind the icon;
  - chips, segmented controls, tabs, filter pills, action bar buttons, swipe actions, and player
    buttons answer with the same scale and surface step.
- **Touch latency:** tappable controls carry `touch-action: manipulation` where custom pointer
  gestures do not already take `touch-action: none`.
- **Reduced motion:** under `prefers-reduced-motion: reduce`, the surface colour step stays and the
  scale transform is dropped.

### Focus rings

Keyboard focus rings (`:focus-visible`) are **2 px** in the accent colour, follow each control's
own border radius, and are never clipped by an ancestor scroll container:

- The strip of `.filters` on a phone scrolls sideways and keeps enough vertical and horizontal
  padding so the full `2 px` ring and offset fit inside its clipping box.
- Pill buttons (such as the resume chip's `"Start over"`) and circular icon buttons (including
  header icons and the update-note dismiss button) carry matching rounded or circular rings.
- Adjacent swipe actions draw an inset focus ring with their own radius so the ring is never cut to
  a hairline.

### Working

A button that waits for an answer carries `aria-busy="true"`: it keeps its size and place, turns a
small ring where its word was, and takes no second press. Under reduced motion the word stays.

### Asking first

Something that cannot be taken back asks once, in place. `ConfirmButton` is an icon button whose
first press turns it into a red button with the word on it, and whose second press acts. Escape, a
press anywhere else, or four seconds turn it back. A double tap never counts as both. On a page or
sheet that is about that one thing, a worded button is clear enough by itself.

### Unavailable controls

A control that cannot act is either **absent** or looks unmistakably **unavailable** — never
identical to a working control:

- **Always absent when unavailable (never rendered `disabled`):** all player controls, `.chip-btn`,
  `.seg button`, `.tabs button`, `.filters button`, `.swipe-action`, and `.update-note-dismiss`.
  Tests fail if a view renders any of these with `disabled`. The one exception is Next in the small
  player: on the last song it stays, disabled, so that Pause does not move under the finger.
- **Disabled when temporarily unavailable:** standard `.btn` variants and `.bar4 button` (including
  `.viewer-bar .bar4 button`, where `"Open in…"` disables while staging). Every disabled control
  shares the common unavailable look: **45 percent opacity**, `cursor: default`, and no press
  response.

## Shared pieces

Every screen draws these with the components in `views/common.js`, so they look and answer alike:

- **`Menu`** holds the actions of an object that do not deserve a button of their own. It is a
  popover beside its button in a wide window and a sheet from the bottom edge on a phone. Arrow
  keys, Home, End and typing move through it. `MenuPopup` opens the same menu at a pointer.
- **`Sheet`** hangs on its handle on a phone: pull it down and it goes. In a wide window it is a
  dialog. Escape and a press beside it close it.
  The `.actions` it ends with stay in view while the rest scrolls. A part that takes the place of
  the first page is a `step`: the button that opens it has its name as `data-step` and gets the
  focus back.
- **`Choices`** is one of several, as rows, chips or a segmented control. Tab reaches the chosen one
  and the arrow keys choose another. Where each needs a line of explanation, it is `ChoiceList`.
- **`SwipeRow`** follows the finger and rests open or closed. A swipe is only ever a shortcut: what
  it offers is also reachable without one.
- **`Loading`** holds still bars where rows will be. They appear after a moment, and a screen reader
  hears words only after 400 ms.
- **`Empty`** says what belongs on the screen and offers the one action that fills it.
- **`Notice`** says what went wrong in one sentence that names the machine, and offers "Try again"
  where trying again can help. The code, the reason and the hint are for Technical details.
- **`Output`** shows what a program printed, newest at the end. It follows new lines until the
  person scrolls up to read, and keeps their place when earlier lines come in above.

A list row says what happened in a word only when it did not simply finish.

## Traces and bars

A machine shows activity as a trace and capacity as a bar: processor and graphics load move, and
the movement is the information; memory, graphics memory, storage and battery are how full
something is. On the Overview each activity is a large figure over its trace, side by side, and
each capacity is one line of name, bar and value in three shared columns. In the machine list the
processor's trace is the floor of the row, so a machine that is on is one with a line under it: the
row needs no status dot, and a list no rules between rows.

- **Trace:** inline SVG, 44 px tall on the Overview, 22 px in the list (15 px when compact), the
  full width, the vertical axis fixed at 0 to 100 percent, no axes or labels. The line is 1.25 px
  in the text colour at 72 percent opacity, with the area under it at 7 percent once there are
  three samples. The newest sample is a 5 px dot at the right edge, green in the list because the
  machine is on; on a new sample the path is redrawn (it never slides) and only the dot eases to
  its new height. A stretch shorter than one refresh starts with a level stroke, so a trace that
  has only just started is never a lone dot.
- **Time nobody saw** is a dotted line along the floor: before the first sample, between two that
  are more than three refresh intervals apart, and after the last one once it is that old. A line
  never bridges it, and an old dot turns grey and stays where it was.
- **The same stretch of time** is shown by every trace on a screen: two minutes at first, growing
  to ten as samples arrive. The list and the Overview share one history, so a trace is already
  there when a machine opens. It lives in memory only.
- A trace is amber with its reading and `aria-hidden`; the reading carries `role="img"` and a label
  such as "Processor, 34 percent, 64 degrees".
- **Bar:** 4 px. Its width eases when a value changes, never on first paint.
- **Values** are the interface's sans with tabular digits, so a changing number never moves its
  neighbours. In the list the three figures keep their columns from row to row, and one legend
  above them says what they are; each figure still names itself to a screen reader.
- Reduced motion turns the easing, the attention strip's fade and the row pulse off.

## Checks

- `node scripts/ui-contact-sheet.mjs --check` renders every icon at 24 px inside `.btn.icon` across
  device pixel ratios 1, 2, and 3 and every button kind in resting, pressed (`:active`), focused
  (`:focus-visible`), and disabled/absent states in light and dark themes, printing bounding-box
  and DPR-3 ink-centroid offsets and failing if any icon exceeds `0.35 px`.
- Unit and browser tests verify that every icon name used in views exists in `apps/ui/icons.js`,
  that never-disabled controls are never given `disabled`, that every button kind changes computed
  style within one frame of `pointerdown`, and that focus rings on `.tabs` and `.filters` are
  never cut.
