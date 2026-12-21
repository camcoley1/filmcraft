# Captions

FilmCraft keeps captions on **caption tracks** in the sequence, shown in their own area above the
video tracks (as Premiere does). Caption tracks are saved in the `.fcproj` (project format
version 2; version 1 projects open with no caption tracks).

## Model

- **Caption track** (`CaptionTrack`, `crates/project/src/caption.rs`): name, format (`Subtitle`,
  `CEA-608`, `CEA-708`, `Teletext`), language, output eye (shown in the Program monitor and
  burned in on export), lock, sync lock, and a **track style**:
  font family and font style (`fontStyle`, default `SemiBold`, resolved like graphic text: the
  nearest weight when the family has no face of that name), font size (pixels at 1080 lines, scaled to the frame), text colour, background box and its colour,
  outline width and colour, alignment (left/centre/right), position (top/middle/bottom) and
  margin (a fraction of the frame height, default 0.08; `captions.setStyle` clamps it to 0–0.45),
  line spacing, a highlight colour and a word animation (both off by default; see
  [Animated captions](#animated-captions)).
- **Caption**: in/out in exact `Tick`s, text (lines separated by `\n`; `<i>`, `<b>`, `<u>` kept
  as written), optional speaker, the WebVTT cue id and cue settings, kept for round trips, and
  optional **word timings** (`words`: start, duration and text of each word, in sequence ticks).
  Captions on a track never overlap.

## Files

| Format | Import | Export | Notes |
|---|---|---|---|
| SubRip `.srt` | ✓ | ✓ | Forgiving reader (BOM, UTF-16, Windows-1252, CRLF, missing indexes, `,`/`.` ms, missing hours). |
| WebVTT `.vtt` | ✓ | ✓ | Keeps cue ids, cue settings, `<v Speaker>`, STYLE/REGION/NOTE blocks. `line:N%` and `align:` are honoured when drawing. |
| Scenarist SCC `.scc` | ✓ | ✓ | CEA-608 at 29.97 fps. Reads pop-on, roll-up and paint-on; writes pop-on with drop-frame (default) or non-drop timecode. SCC and MCC time codes (export and caption sidecars) count from the sequence's start timecode with its label kept (01:00:00:00 at 25 fps is 01:00:00;00), and import counts them back from it when the file starts at or after it. |

`File ▸ Import` (or dropping a file) recognises caption files by extension and content and adds a
new caption track to the open sequence (a sequence is created when none is open). Cue times are
snapped to the sequence's frames. `File ▸ Import ▸ Captions…` imports one caption file; when the import
skipped or changed part of it (stray text, a cue that ends before it starts), a dialog lists
`captions.import`'s `warnings` until Close. `File ▸ Export ▸ Captions…` (and **Export captions…** in the Text
panel) opens Caption Export Settings: pick the File Format (SRT, WebVTT, SCC, MCC, EBU STL, TTML or
DFXP; the last choice is offered next time) and, when the sequence has more than one caption track,
the Caption Track to write (the Text panel's button offers the track shown there; the menu starts on
the first track), then the file name in a save panel that offers only
that format. A name typed with another caption format's extension (`subs.srt` with WebVTT chosen)
is written in that format, since that is the file the save panel asked about; any other name gets
the chosen format's extension (`subs` becomes `subs.vtt`). If a file with that new name already
exists, nothing is exported, because the save panel only asked about replacing the name as typed.
For example, with WebVTT chosen, typing `keep` when `keep.vtt` already exists leaves `keep.vtt`
untouched and the status line says so; choosing `keep.vtt` itself in the save panel, which then asks
before replacing it, replaces it. Given a `path` (agents, the CLI), `captions.export` takes the
format from `format` or from the file extension. Its result's `warnings` names each character the file
cannot carry: SCC and MCC drop the ones CEA-608 has no code for (such as …) or send a close one
(’ as '), and the CEA-708 service in MCC sends `?` for the ones it has no code for (such as —).

An MCC has a packet only on the frames with caption data. **A Packet on Every Frame** in Caption
Export Settings (`"everyFrame": true`) writes one on every frame, with no caption data where there
is none, as SDI and frame-wrapped MXF (SMPTE 436M) carry them. It runs to where an Entire Sequence
export ends (the last video or audio clip, or the last caption when there is none). An export's MCC
sidecar does the same over the frames it exports with `"captionSidecarEveryFrame": true` on
`file.exportMedia`, next to `"captionSidecar": "mcc"`. It is written even when the sequence has no
captions or no caption track (empty packets only), and the option without `captionSidecar` is
refused. MCC is written at 29.97 fps, so both need 29.97 fps video (the sequence's, or
the export's frame rate) and are refused otherwise, and they cover at most 24 hours. On the desktop
the file is written as it is made, not held in memory; in the browser it is built in memory.
A ranged sidecar pads only the exported frames: it starts at the first exported frame, and after
the last one it has at most the clear of a caption still on screen there. So a caption that starts
at the first exported frame, or less than its loading time after it, has no frames before it to
load in (CEA-608 loads two characters a frame). The first caption is then painted on from its start frame
instead, so its text shows a few frames after that frame rather than up to about a second late; a
sparse sidecar loads it in the frames before the range.

Details of each format and the SCC encoder are in craft-libs' [`crates/captions/README.md`](https://github.com/storytold/craft-libs/blob/main/crates/captions/README.md); FilmCraft's side (track mapping, burn-in) is in [`crates/captions/README.md`](../crates/captions/README.md).

## Editing

| Command | Menu / shortcut | Params |
|---|---|---|
| `captions.newTrack` | Sequence ▸ Captions ▸ Add New Caption Track… (⌥⌘A) | `format`, `name`, `language` |
| `captions.add` | Sequence ▸ Captions ▸ Add Caption at Playhead (⌥⌘C) | `track`, `text`, `time`, `durationSeconds` (3) |
| `captions.next` / `captions.previous` | Sequence ▸ Captions ▸ Go to Next/Previous Caption Segment (⌥⌘↓/↑) | |
| `captions.showAll` / `captions.hideAll` | Sequence ▸ Captions | |
| `captions.split` | Text panel ✂; Razor tool on a caption (⇧: every caption track) | `caption`, `time` (default: every caption under the playhead) |
| `captions.merge` | Text panel | `captions` (consecutive, one track) |
| `captions.setText` | Text panel text field | `caption`, `text`, `speaker` |
| `captions.setTimes` | Text panel in/out fields | `caption`, `start…`/`end…` (`Time` ticks, `Frame`, `Seconds`, `Timecode`) |
| `captions.trim` | drag a caption edge in the timeline | `caption`, `edge` (`in`/`out`), `delta` or `deltaFrames` |
| `captions.move` | drag a caption in the timeline | `captions`, `delta` or `deltaFrames` |
| `captions.duplicate` | ⌥-drag a caption in the timeline | `captions`, `delta` or `deltaFrames` — copies on the same tracks, overwriting what is there |
| `captions.delete` | Edit ▸ Clear / Ripple Delete with captions selected | `captions`, `ripple` |
| `edit.copy` / `edit.cut` / `edit.paste` / `edit.pasteInsert` | ⌘C / ⌘X / ⌘V / ⇧⌘V with only captions selected | captions paste at the playhead on the tracks they came from, overwriting (Paste Insert pushes later captions on); Paste places whichever of clips or captions was copied last |
| `captions.select`, `captions.goTo` | click / number button | `captions`, `add` / `caption` |
| `captions.setTrack` | caption track header (eye, lock) | `track`, `name`, `format`, `language`, `enabled`, `locked`, `syncLock` |
| `captions.setStyle` | Text panel style strip | `track`, `font`, `fontStyle`, `size`, `color`, `background`, `backgroundColor`, `outline`, `outlineColor`, `align`, `anchor`, `margin`, `lineSpacing`, `highlight` (`#rrggbb[aa]` or `none`), `animation` (`none`/`karaoke`/`pop`/`boxed`), `highlightColor` (karaoke), `popScale` (pop, 0.5–3), `boxColor` and `boxPad` (boxed, pixels at 1080 lines, 0–200), `safeArea` (`top`/`middle`/`bottom`), `reset` |
| `captions.deleteTrack` | | `track` |
| `captions.import` / `captions.export` | File ▸ Export ▸ Captions… | `path`; import: `name`, `language` (default: the file's TTML `xml:lang`, else `en`); export: `format`, `track`, `dropFrame`, `everyFrame` (MCC). TTML and DFXP exports write the track's language as `xml:lang` |
| `captions.list` | (query) | `track`: tracks, styles (with `highlight`, and `animation` with its parameters in `captions.setStyle` names) and captions with timecodes and their word-timing count `words` (a `track` that names no caption track is an error) |

Tracks are addressed by id or `"C1"`, `"C2"`… (top first). Edits are limited by neighbouring
captions and a one-frame minimum. Sync-locked caption tracks follow insert, extract, ripple delete and ripple trim
edits on the media tracks (a caption across an insert point is split). `Add Edit to All Tracks` (⇧⌘K)
also splits captions.

## Timeline and Text panel

- Caption rows: header with `C1…` badge, lock, output eye, name and format; caption blocks in
  violet showing their text (Arabic and Hebrew in reading order from the block's right edge). Click selects (⌘/⇧ adds), drag moves (the whole selection; ⌥-drag
  copies), edge drag trims, the Razor tool cuts, double-click
  opens the Text panel. Automation ids: `timeline.caption.<id>`,
  `timeline.captionTrack.C1[.locked|.enabled]`.
- **Text panel ▸ Captions**: search, track picker (also creates tracks of each format), add /
  split / merge / delete / export buttons, the list of segments with editable in/out timecodes
  and text (committed when the field loses focus), and the track style strip (font, font style, size, colour, box,
  Word by word and its highlight colour, alignment, position; the strip's Style menu has the Word
  Animation and 9:16 Safe Area submenus). The list keeps the caption under the playhead in view (centred as the
  playhead reaches it, not while a field is being edited). Automation ids: `text.tab.Captions`, `text.captions.add|split|merge|delete|export|search|track`,
  `text.captions.<id>.in|out|text|goto|row`, `text.captions.style.*`.

## Burn-in

The Program monitor shows the visible caption tracks. On export, `file.exportMedia`
`{"burnCaptions": true}` (Export mode: **Burn Captions Into Video**) draws them into every frame.
Captions are set in the track's font and font style (Inter SemiBold by default, OFL, bundled) by the text engine (`crates/text`: shaping,
kerning, bidi); italics/bold markup is not yet drawn differently. The captions of a nested sequence
are part of the nest's picture: they are drawn wherever the nest is shown, in the Program monitor
and in every export, whether or not the outer sequence shows or burns in its own.

Export mode warns (`export.captions.warning`) before a video export when enabled caption tracks have
visible text in the selected range that the file would not contain. Its **Burn Captions Into Video**
action (`export.captions.burn`) turns burn-in on, announces "Caption burning is enabled." and moves
focus to Send to Queue. The warning stays away when burn-in is on, for audio-only exports, when the
range has no visible text on an enabled track, and when a caption sidecar is set and the text is on
the sidecar's track. The sidecar holds only the first caption track, so text on other enabled tracks
still triggers the warning. Exporting without captions remains possible.

Without an Out point (and for Entire Sequence), an export ends with the last video or audio
clip: captions that run past it are cut there instead of adding black frames, and a caption
sidecar stops at the same point. Where no clip is left after the export's start (a sequence with
only captions, or an In point placed in the captions past the last clip), it ends with the
captions. An Out point or a custom range exports whatever it covers.

## Animated captions

Two ways of animating the words of a track, one at a time (`captions.setStyle` turning one on
turns the other off, and `animation` `none` turns both off; a style holding both, from a hand-edited file, draws the animation):

- **Word by word** (`highlight`): the word being spoken is drawn in the highlight colour. With
  word timings it is the word whose timing holds the playhead, so nothing is marked in a pause,
  before the first word or after the last, and of a word written twice only the occurrence being
  spoken is marked. Without word timings each word is timed by its share of the caption's length.
- **Word Animation** (`animation`), for captions with word timings only (others draw statically):

| `animation` | Effect | Parameters |
|---|---|---|
| `none` | static (default) | |
| `karaoke` | every word whose start has passed takes the highlight colour: in a pause the words spoken so far stay lit, after the last word all are | `highlightColor` |
| `pop` | the word being spoken is drawn larger around its centre and baseline; none in a pause | `popScale` (1.25) |
| `boxed` | a filled box behind the word being spoken; none in a pause | `boxColor`, `boxPad` (10 px at 1080 lines) |

Captions made by **Create Captions** from a transcript (`transcript.createCaptions`) carry the
transcript's word timings. A transcript token that holds several words (a recogniser may return
"New York" as one token) becomes one timing per word, sharing its time evenly; empty tokens are
skipped. The Program monitor and export draw animations the same way. Animations are burn-in only:
SRT, WebVTT and the other caption files are written exactly as before, without word timing.

How word timings (sequence times) follow edits:

- moving a caption (move, Set In/Out by the same amount on both edges, paste, duplicate, ripple
  delete, insert or extract after it) moves its words;
- trimming (including Set In/Out of one edge and an overwrite that cuts a caption back) keeps the
  words where they are and clamps them into the caption (a word outside it becomes zero-length at
  that edge; words are never dropped while the text still shows them);
- an extract through a caption maps its words through the closed gap (words inside the range
  collapse onto the cut); a ripple speed change retimes them with the clip;
- splitting gives each half the words that start on its side and cuts the text at that word
  boundary with its markup kept: line breaks and entities stay, a leading `{\an8}`-style override
  starts both halves, and an inline tag open across the cut is closed on the left and reopened on
  the right (if all words start on one side, or the cut cannot be placed, both halves keep the
  whole text and all words);
- merging joins the word lists; editing the text keeps the words only while they still spell it
  word for word (line breaks and markup may change), otherwise they are cleared.

`safeArea` sets the ordinary `anchor` and `margin` to keep a caption on a 9:16 picture clear of the
buttons that short-video apps draw over it (top 0.12, bottom 0.22 of the frame height; middle
centres the caption and leaves the margin as it is); `anchor` or `margin` given in the same call
win.

Project files keep the word timings under `words` and the animation under `animation`, the keys
the fork's earlier builds wrote, without a schema change; a build that does not know them drops
them when it saves.
