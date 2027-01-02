#!/usr/bin/env python3
"""Writes docs/assets/hero.svg: the README's animated hero.

An 18 second loop on the suite's desk, the same Tuesday afternoon every
Lamproom hero shows, under the real waybar. A call in Chrome already has the
mic, so the Logbook lamp is frost and says chrome. A click on the lamp
springs the drawer out of it on the Now tab: the mic is in use, Logbook is
not recording, and Chrome has it. Record meeting puts the lamp on air: red
with a running clock, do not disturb on (Telegraph's bell crosses out
and Tannoy's pill drops the song title). Time skips ahead into the
second chunk, a Mark lands, and Stop hands the meeting to its transcript:
the lamp goes amber through 1/3, 2/3, 3/3 while the drawer shows the piece
running in Switchyard, do not disturb ends and the song comes back. When the
transcript is ready the lamp is frost again, since Chrome still has the mic,
and the meeting tops the recent list with its transcript to copy. That is clicked, a click in
the notes closes the drawer, and the transcript lands in the notes.

The bar, the drawer's look and the desk come from dot-files' herokit
(docs/bar/herokit, beside this checkout; DOT_FILES=<dir> points elsewhere):
the bar is drawn from the real waybar config, the drawer's sizes and colors
from bar-anchor's look.css and palette.rs and from this repo's
crates/logbook-board/src/style.css. The drawer below is built widget for
widget the way crates/logbook-board/src/drawer.rs builds it, so the hero and
the drawer change together. dot-files' desktop tour runs the part above
the panel mark to show this drawer in its own hero.

Every name, time and file is made up.

Pure CSS animation inside the SVG, so GitHub plays it in an <img>. With
reduced motion it is a still of the open drawer on air.

    python3 docs/assets/hero.py
"""

import os
import sys
from dataclasses import dataclass
from pathlib import Path

sys.dont_write_bytecode = True  # leave no __pycache__ in dot-files
if "herokit" not in sys.modules:  # dot-files' build.py has it loaded already
    sys.path[:0] = [p for p in [os.environ.get("HEROKIT") or os.path.expanduser("~/Sites/herokit"), os.path.join(os.environ.get("DOT_FILES", os.path.expanduser("~/Sites/dot-files")), "docs/bar")] if os.path.isdir(p)]
import herokit as kit  # noqa: E402
from herokit.ui import Widget, decorate  # noqa: E402

APP = Path(__file__).resolve().parents[2]

# ---------------------------------------------------------------- the drawer
# crates/logbook-board/src/drawer.rs, widget for widget. The look is
# bar-anchor's with Logbook's own stylesheet on top, as the drawer loads it.

LOOK = kit.Look(app_css=APP / "crates/logbook-board/src/style.css")
DRAWER_W = 440  # logbook-core's config.rs: drawer.width

# drawer.rs's glyphs (Material Design Icons in the Nerd Font).
MIC, PEOPLE, SCREEN, COPY = "\U000f036c", "\U000f0849", "\U000f0379", "\U000f018f"
FOLDER, STOP, FLAG, PLAY = "\U000f0770", "\U000f04db", "\U000f023b", "\U000f040a"
NOTE, PLUS, DOC, CAMERA = "\U000f03eb", "\U000f0415", "\U000f0219", "\U000f05a0"
TABS = ["Now", "Recordings", "Transcripts", "Dictations"]


def button(glyph: str, text: str, cls=(), spot=None) -> kit.Button:
    """drawer.rs button(): the glyph and the words in a row, 6 apart. An icon
    button keeps its empty label, so the spacing stays."""
    words = kit.Label(text)
    words.visible = True
    return kit.Button(kit.HBox([kit.Label(glyph, "glyph"), words], 6), cls, spot=spot, valign="center")


def lab_row(left: str, right: str = "") -> kit.Box:
    """drawer.rs lab_row(): a card's heading, a word on its right."""
    l = kit.Label(left.upper(), "t-label", hexpand=True, ellipsize=True)
    return kit.HBox([l] + ([kit.Label(right.upper(), "t-label")] if right else []), 6)


def card(children, tone="") -> kit.Box:
    """bar-anchor's kit::card(): outlined in its color, or quiet."""
    return kit.VBox(children, 6, ["k-card", *(["k-outline", f"k-{tone}"] if tone else ["k-quiet"])])


class Clock(kit.Label):
    """The big clock. `tick`, when given, draws it a second at a time: it
    gets the clock's <text> and its own text, and returns what to draw."""

    def __init__(self, text, cls, tick=None, **kw):
        super().__init__(text, cls, **kw)
        self.tick = tick

    def draw_content(self, ctx, path, x, y, w, h):
        n = len(ctx.out)
        super().draw_content(ctx, path, x, y, w, h)
        if self.tick:
            ctx.out[n:] = [self.tick("".join(ctx.out[n:]), self.text)]


# The level meter's bars breathe where a page carries this CSS (the hero
# and dot-files' tour); elsewhere they stand still.
METER_CSS = (
    ".lbm { transform-box: fill-box; transform-origin: center; animation: lbm .5s ease-in-out infinite alternate; }\n"
    "@keyframes lbm { from { transform: scaleY(.25); } }\n"
    "@media (prefers-reduced-motion: reduce) { .lbm { animation: none !important; } }"
)


class LevelMeter(Widget):
    """meter.rs: 18 bars in a 108x26 area, in `.meter.stop`'s color, each
    in METER_CSS's class `lbm`."""
    node = "drawingarea"
    LEVELS = (.3, .55, .8, .45, .95, .6, .35, .7, 1, .5, .4, .85, .65, .3, .75, .9, .5, .6)

    def __init__(self):
        super().__init__(["meter", "stop"], size=(18 * 6, 26), valign="center")

    def draw_content(self, ctx, path, x, y, w, h):
        c = ctx.look.style(*path).color
        slot = w / len(self.LEVELS)
        bw = max(2.0, slot * 0.6)
        for i, v in enumerate(self.LEVELS):
            bh = max(2.0, h * (0.12 + 0.88 * v))
            anim = (f' class="lbm" style="animation-duration:{0.31 + (i * 7 % 5) * 0.07:.2f}s;'
                    f'animation-delay:-{i * 0.13:.2f}s"')
            ctx.out.append(f'<rect{anim} x="{x + i * slot + (slot - bw) / 2:.1f}" y="{y + (h - bh) / 2:.1f}" '
                           f'width="{bw:.1f}" height="{bh:.1f}" rx="{bw / 2:.1f}" {c.paint()}/>')


class Progress(Widget):
    """A GtkProgressBar: progressbar.prog > trough > progress."""
    node = "progressbar"

    def __init__(self, fraction: float):
        super().__init__(["prog"])
        self.fraction = fraction

    def content_h(self, ctx, path, w):
        return ctx.look.style(*path, "trough").min_height

    def draw_content(self, ctx, path, x, y, w, h):
        tr = ctx.look.style(*path, "trough")
        decorate(ctx, tr, x, y, w, h)
        if self.fraction > 0:
            decorate(ctx, ctx.look.style(*path, "trough", "progress"), x, y, w * self.fraction, h)


@dataclass(frozen=True)
class Rec:
    """A recording in the list: drawer.rs row()."""
    kind: str  # meeting | screen
    when: str  # today 10:02
    sub: str  # 30 min · transcript ready
    action: str = ""  # Copy | Transcribe | Open | "" (the folder only)


@dataclass(frozen=True)
class Job:
    """The transcript being made: render_work()."""
    meeting: str
    piece: int
    total: int
    fraction: float
    eta: str = ""
    runner: str = "switchyard"


@dataclass(frozen=True)
class Now:
    """The Now tab: the header's lamp, what records now (a meeting's chunk
    and marks), who else has the mic, the transcript being made, and the
    three most recent recordings."""
    lamp: str  # off | mic | recording | transcribing
    chunk: int = 0  # a meeting on air, in this chunk
    clock: str = "00:00:00"
    marks: tuple = ()  # the marks' clocks
    dnd: bool = False  # Logbook holds do not disturb
    others: tuple = ()  # (name, app, source)
    job: Job | None = None
    recent: tuple = ()
    total: int = 0
    today: int = 0
    folder: str = "~/Audio"  # the meeting folder's parent


# lamp_status() and the chip's words in render().
LAMPS = {"off": ("idle", "off air"), "mic": ("frost", "mic in use"), "recording": ("stop", "on air"),
         "transcribing": ("caution", "transcribing")}


def rec_row(r: Rec, i: int) -> kit.Box:
    glyph, kind = (PEOPLE, "Meeting") if r.kind == "meeting" else (SCREEN, "Screen")
    head = kit.HBox([kit.Label(kind, "title", hexpand=True, ellipsize=True), kit.Label(r.when, "dim small")], 8)
    text = kit.VBox([head, kit.Label(r.sub, "dim small", ellipsize=True)], 1, hexpand=True)
    folder = button(FOLDER, "", "flat-chip icon", spot=f"folder:{i}")
    row = [kit.Label(glyph, "glyph kind"), text]
    if r.action == "Copy":
        chips = [button(COPY, "For agent", "flat-chip", spot=f"agent:{i}"),
                 button(COPY, "Transcript", "flat-chip", spot=f"copy:{i}"),
                 button(NOTE, "Write brief", "flat-chip", spot=f"brief:{i}"), folder]
        return kit.VBox([kit.HBox(row, 10), kit.HBox(chips, 6, "chips")], 5, "row")
    if r.action == "Transcribe":
        row.append(button(DOC, "Transcribe", "flat-chip"))
    if r.action == "Open":
        chips = [button(PLAY, "Open", "flat-chip", spot=f"open:{i}"),
                 button(CAMERA, "Frame", "flat-chip", spot=f"frame:{i}"), folder]
        return kit.VBox([kit.HBox(row, 10), kit.HBox(chips, 6, "chips")], 5, "row")


def footer_hints(hints) -> kit.Box:
    """bar-anchor's kit::footer_hints(): keycaps with their words."""
    return kit.HBox([kit.HBox([kit.Label(k, "key"), kit.Label(what, "k-hint-text")], 4) for k, what in hints],
                    8, "k-footer-hints")


def quick_note() -> kit.Box:
    """render_live()'s row for a typed mark: its kind, the note and Add."""
    entry = kit.HBox([kit.Label("Quick note aside (press n)...", "dim", hexpand=True, ellipsize=True)], 0, "note-entry",
                     hexpand=True)
    entry.node = "entry"
    return kit.HBox([kit.Button("mark", "tag-chip"), entry,
                     button(PLUS, "", "flat-chip icon")], 6)


def marks_well(marks) -> kit.Box:
    """drawer.rs marks_well(): the last four, the time and its note."""
    return kit.VBox([kit.HBox([kit.Label(m, "mark-ts"), kit.Label("(bookmark)", "mark-line", hexpand=True)], 6)
                     for m in marks[-4:]], 3, "marks-well")


def live(s: Now, tick=None) -> list:
    """render_live(): the meeting on air, or the mic card."""
    if s.chunk:
        rows = [lab_row(f"Meeting \u00b7 chunk {s.chunk} \u00b7 default input", "dnd on" if s.dnd else ""),
                kit.HBox([Clock(s.clock, "big stop", tick, hexpand=True), LevelMeter()], 12)]
        rows.append(quick_note())
        if s.marks:
            rows.append(marks_well(s.marks))
        rows.append(kit.HBox([button(STOP, "Stop", "danger", spot="stop"), button(FLAG, "Mark", spot="mark"),
                              button(NOTE, "Note", spot="note")], 8, "actions"))
        return [card(rows, "stop")]
    using = bool(s.others)
    return [card([
        kit.HBox([*lab_row("Mic", "in use" if using else "closed").children, button(CAMERA, "", "flat-chip icon")], 6),
        kit.Label("Logbook is not recording." if using else "Nothing is listening. No app has the mic open.",
                  wrap=True),
        kit.HBox([button(PEOPLE, "Record meeting", "primary", spot="record-meeting"),
                  button(SCREEN, "Record screen", spot="record-screen"),
                  button(MIC, "Dictate", spot="dictate")], 8, "actions"),
    ])]


def panel(s: Now, tick=None) -> kit.Drawn:
    status, chip = LAMPS[s.lamp]
    page = [kit.VBox(live(s, tick), 10)]
    if s.others:
        rows = [lab_row("Also using the mic", " \u00b7 ".join(o[0] for o in s.others))]
        for name, app, source in s.others:
            rows.append(kit.HBox([kit.Label(MIC, "glyph frost"),
                                  kit.Label(f"{name} ({app})", hexpand=True, ellipsize=True),
                                  kit.Label(source, "dim", ellipsize=True)], 8))
        page.append(kit.VBox([card(rows)], 0))
    if s.job:
        j = s.job
        page.append(kit.VBox([card([
            lab_row(f"Transcribing \u00b7 meeting {j.meeting}", j.runner),
            kit.HBox([kit.Label(f"Piece {j.piece} of {j.total}", hexpand=True), kit.Label(j.eta, "caution")], 8),
            Progress(j.fraction),
        ], "caution")], 0))
    if s.recent:
        page.append(kit.VBox([lab_row("Recent", f"{s.total} in all")]
                             + [rec_row(r, i) for i, r in enumerate(s.recent[:3])], 6))
    return kit.Panel(LOOK, "logbook", DRAWER_W, [
        kit.header("LOGBOOK", sub=f"{s.today} recording{'' if s.today == 1 else 's'} today \u00b7 {s.folder}",
                   status=status, chip=chip),
        kit.tabs(TABS, "Now", scroll=True),
        kit.VBox(page, 10),
        footer_hints([("1-4", "tabs"), ("r", "meeting"), ("s", "screen"), ("m", "mark"), ("n", "note"), ("Esc", "close")]),
    ], spacing=12).draw()


# The story's moments, for the hero here and the dot-files tour. What each
# shows (the words, the tallies, the order, the layout) is what the real
# logbook-board --render drew when a stand-in daemon served it these
# snapshots (dot-files' docs/bar/README.md, "Checking a hero against its
# drawer").
CHROME = (("chrome", "Google Chrome", "Shure MV7"),)
OLDER = (
    Rec("meeting", "today 10:02", "30 min \u00b7 no transcript", "Transcribe"),
    Rec("screen", "today 09:15", "2:14 \u00b7 recording-20261110-091532.mp4", "Open"),
    Rec("screen", "yesterday 16:40", "0:48 \u00b7 recording-20261109-164011.mp4", "Open"),
)
STARTED = "today 14:07"  # 24 minutes before the desk's 14:32
NEW = Rec("meeting", STARTED, "24 min \u00b7 1 mark \u00b7 transcribing")
MARK_AT = "00:24:13"

MIC_IN_USE = Now("mic", others=CHROME, recent=OLDER, total=18, today=2)
ON_AIR = Now("recording", chunk=1, dnd=True, others=CHROME, recent=OLDER, total=18, today=2)
CHUNK_2 = Now("recording", chunk=2, clock="00:24:12", dnd=True, others=CHROME, recent=OLDER, total=18, today=2)
MARKED = Now("recording", chunk=2, clock=MARK_AT, marks=(MARK_AT,), dnd=True, others=CHROME, recent=OLDER,
             total=18, today=2)


def transcribing(piece: int, fraction: float, eta: str) -> Now:
    return Now("transcribing", others=CHROME, job=Job(STARTED, piece, 3, fraction, eta), recent=(NEW,) + OLDER,
               total=19, today=3)


# Job.eta(): the time spent so far over the audio done, times the audio left.
PIECES = (transcribing(1, 0.0, ""), transcribing(2, 600 / 1453, "~1 min left"),
          transcribing(3, 1200 / 1453, "under a minute left"))
DONE = Now("mic", others=CHROME, recent=(Rec("meeting", STARTED, "24 min \u00b7 1 mark", "Copy"),)
            + OLDER, total=19, today=3)

# The moments dot-files' tour shows (docs/bar/apps.py), and each look by
# name, for `preview.py --panel logbook mic` there.
MOMENTS = {"mic": MIC_IN_USE, "onair": CHUNK_2, "marked": MARKED, "transcribing": PIECES[0], "ready": DONE}
PANELS = {name: (lambda s=s: panel(s)) for name, s in MOMENTS.items()}


def draw_drawer(s: Now):
    """One state of the drawer, for dot-files' tour: (svg, height, spots),
    spots as (x, y, w, h) in the drawer's own coordinates: tab:<name>,
    record-meeting, record-screen, dictate, stop, mark, copy:<i>, open:<i>
    and folder:<i> (the recent rows)."""
    p = panel(s)
    return p.svg, p.h, p.spots


def center(spot):
    x, y, w, h = spot
    return x + w / 2, y + h / 2


# ---- end of the panel ----
# dot-files' bar hero (docs/bar/apps.py) runs everything above this line
# to draw the panel in its own tour, so keep the panel's code above it and
# the story below it.

import bar  # noqa: E402
from svgkit import CUT, DIM, FG, FROST, Svg, at, visible_points  # noqa: E402

T = 18.0  # loop seconds
CLICK_LAMP, OPEN = 1.0, 1.08
LAG = 0.1  # a click reaches the daemon, and its snapshot comes back
CLICK_RECORD = 2.5
REC = CLICK_RECORD + LAG  # on air: 00:00:00
SKIP = REC + 2.0  # the clock skips ahead (a time lapse)
CHUNK2 = SKIP + 0.6  # past 15:00, the second chunk starts
ONWARD = SKIP + 0.9  # 00:24:12, one second at a time again
CLICK_MARK = 6.7
CLICK_STOP = 8.7
STOPPED = CLICK_STOP + LAG  # the transcript runs: 1/3, 2/3, 3/3, two seconds each
READY = STOPPED + 6.0
CLICK_COPY = 15.5
CLICK_OUT = 16.4
PASTE = 16.9  # the transcript lands in the notes
CLEAR = 17.6
STILL = 7.6  # reduced motion: on air, one mark, the drawer open

# The README's alt text says the same.
ALT = (
    "A dark desktop under a floating Gantry bar of frosted pills. Meeting notes are open in Neovide, a call in Chrome "
    "has the mic, and Logbook's 5-bar VU meter is frost with the word chrome and a pip on the active workspace. A click on the lamp opens the Logbook drawer "
    "on its Now tab: the mic is in use and Logbook is not recording, with Record meeting, Record screen and "
    "Dictate, then chrome (Google Chrome) on the Shure MV7, then the three most recent recordings. Record meeting "
    "puts it on air: the lamp turns red with a running clock, do not disturb turns on, so Telegraph's bell "
    "crosses out and Tannoy hides the song, and the drawer shows the meeting with a big red clock, a level meter, a field for a note, Stop, Mark "
    "and Note. The clock skips ahead into chunk 2, a click on Mark lists it at 00:24:13, and a click on Stop "
    "hands the meeting to its transcript: the lamp turns amber and counts 1/3, 2/3, 3/3 while the drawer shows "
    "the pieces running in Switchyard with a progress bar, do not disturb turns off and the song comes back. When "
    "the transcript is ready the lamp is frost again, since Chrome still has the mic, and the meeting from 14:07 "
    "tops the recent list with its transcript to copy. That is clicked, a click in the notes closes the drawer, and the transcript "
    "lands in the notes."
)

DND = [(REC + LAG, "quiet-dnd"), (STOPPED + LAG, "quiet")]
hero = kit.Hero(T, STILL, ALT, changes={
    # The bar names the focused window: the notes in Neovide.
    "hyprland/window": [(0.0, "notes")],
    "custom/logbook": [(0.0, "mic"), (REC, "recording-start"), (SKIP, "recording-skip"), (ONWARD, "recording"),
                       (STOPPED, "transcribing"), (READY, "mic")],
    # Logbook turns do not disturb on while it records a meeting and gives
    # it back after; Telegraph's bell crosses out, and Tannoy
    # keeps the song title off the bar.
    "custom/telegraph": DND,
    "custom/tannoy": [(REC + LAG, "hidden"), (STOPPED + LAG, "playing")],
})
# The camera: window title through desk pill (keeping Tannoy visible so DND
# hiding the song shows, and Telegraph's bell crosses out), tall enough for
# the drawer on air, with a mark, above the 38 px bar.
VIEW_X, VIEW_R = 309.0, 1447.7
VIEW_W = VIEW_R - VIEW_X
VIEW = kit.View(VIEW_X, 1080 - VIEW_W * kit.CANVAS_H / kit.CANVAS_W, VIEW_W)
hero.view(VIEW)
svg: Svg = hero.svg
svg.css.append(METER_CSS)


def clock_frames():
    """The meeting's clock, (from, to, text): the lamp's own frames, as the
    bar draws them from widgets.py, so the drawer ticks with the bar."""
    out = []
    for a, b, state in hero.bar.segments("custom/logbook"):
        st = bar.ALL["custom/logbook"].w.states[state]
        if not state.startswith("recording"):
            continue
        k = 0
        while a + k * st.every < b - 1e-9:
            out.append((a + k * st.every, min(b, a + (k + 1) * st.every), st.frames[k % len(st.frames)].split()[-1]))
            k += 1
    return out


CLOCKS = clock_frames()


def tick(element: str, text: str) -> str:
    """The big clock, one frame per second of the lamp's."""
    out = []
    for a, b, c in CLOCKS:
        name = svg.keyframes("opacity", visible_points([(a, b)], fade=CUT, loop=T))
        out.append(f'<g class="a" style="animation-name:{name}" opacity="{1 if at([(a, b)], STILL) else 0}">'
                   f'{element.replace(f">{text}<", f">{c}<")}</g>')
    return "".join(out)


# The notes: Neovide on the active workspace, left of the drawer.
NX, NY, NW, NH = 336, 456, 440, 558
hero.window(NX, NY, NW, NH, "neovide \u00b7 ~/Sites/notes/retro.md")


def note(row, s, color=FG, spans=None, bold=False, y=None):
    """A line of the notes, shown during `spans` (always, without)."""
    if spans:
        name = svg.keyframes("opacity", visible_points(spans, fade=CUT, loop=T))
        svg.add(f'<g class="a" style="animation-name:{name}" opacity="{1 if at(spans, STILL) else 0}">')
    svg.text(NX + 20, y or NY + 66 + row * 21, s, 13.5, color, 700 if bold else 400)
    if spans:
        svg.add("</g>")


NOTES = [
    ("# Retro: launch week", FROST, True), ("", FG, False),
    ("## Went well", FROST, True), ("- storefront shipped on Friday", FG, False),
    ("- no pages overnight", FG, False), ("", FG, False),
    ("## To change", FROST, True), ("- fewer late merges", FG, False), ("", FG, False),
]
for i, (s, c, b) in enumerate(NOTES):
    note(i, s, c, bold=b)
# What plan.rs writes for this meeting: the title, the facts, what was
# said, and a heading at the mark.
PASTED = [
    ("# Meeting \u00b7 Tue 10 Nov 2026 14:07", FROST, True), ("", FG, False),
    ("24 min \u00b7 2 chunks \u00b7 1 mark \u00b7 voxtype", DIM, False), ("", FG, False),
    ("Quick look back at launch week, then", FG, False), ("what we change for the next one.", FG, False),
    ("", FG, False), ("## Mark 1 \u00b7 00:24:13", FROST, True), ("", FG, False),
    ("Sam owns the release notes.", FG, False),
]
SHOWN = [(PASTE, CLEAR)]
# Pasted below the cursor's empty line, which keeps the cursor until then;
# vim then names what the paste added.
for i, (s, c, b) in enumerate(PASTED):
    note(len(NOTES) + 1 + i, s, c, SHOWN, b)
note(len(NOTES), "\u2588", FG, [(0.0, PASTE), (CLEAR, T)])
svg.add(f'<path d="M{NX},{NY + NH - 34} H{NX + NW}" stroke="#2a2e35"/>')
note(0, "NORMAL  retro.md", DIM, [(0.0, PASTE), (CLEAR, T)], y=NY + NH - 12)
note(0, f"{len(PASTED)} more lines", DIM, SHOWN, y=NY + NH - 12)

# The drawer: out of the lamp, on air, transcribing, ready.
looks = [(0.0, panel(MIC_IN_USE)), (REC, panel(ON_AIR, tick)), (CHUNK2, panel(CHUNK_2, tick)),
         (CLICK_MARK + LAG, panel(MARKED, tick)), (STOPPED, panel(PIECES[0])), (STOPPED + 2.0, panel(PIECES[1])),
         (STOPPED + 4.0, panel(PIECES[2])), (READY, panel(DONE))]
drawer = hero.panel("custom/logbook", looks, OPEN, CLICK_OUT + 0.05)
hero.click(CLICK_LAMP, "custom/logbook")
for t, spot in ((CLICK_RECORD, "record-meeting"), (CLICK_MARK, "mark"), (CLICK_STOP, "stop"), (CLICK_COPY, "copy:0")):
    hero.click(t, drawer.point(spot, t))
    hero.press(drawer, spot, t)
hero.click(CLICK_OUT, (NX + 300, NY + 500))
hero.rest = hero.to_canvas((NX + 320, NY + 520), 0)

out = hero.render()
Path(__file__).with_name("hero.svg").write_text(out, encoding="utf-8")
print(f"wrote hero.svg ({len(out) // 1024} KB); drawer {DRAWER_W}x{max(d.h for _, d in looks):.0f} "
      f"at ({drawer.x:.0f}, {drawer.bottom - max(d.h for _, d in looks):.0f})")
