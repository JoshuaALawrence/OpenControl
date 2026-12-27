# Research: faster, smaller and more reliable computer control

Research and measurements from December 2026. This page records what other projects and papers
found, which ideas OpenControl adopted, which ones were left out, and what each change measured.

Labels:

- **Measured elsewhere**: a paper or benchmark published the number. We did not repeat it.
- **Seen in code**: we read the source of the project at the commit given.
- **Claimed**: an author or vendor says so, without a method we could check.
- **Measured here**: before and after figures from this repository, see [Results](#results).

## Where the time goes

[OSWorld-Human](https://arxiv.org/abs/2506.16042) (measured elsewhere) timed computer-use agents step
by step. The model's own planning and checking takes **75 to 97%** of the time. Taking the screenshot
takes 0.4 to 1.7% and performing the action 0.7 to 1.6%. Agents also need 2.7 to 4.3 times more steps
than a person.

So the largest gains for a user are fewer model turns, then fewer tokens per turn. Raw server speed
comes third, except where the server was slow enough to notice, such as large WPF windows.

## Findings by area

### Fewer round trips

| Finding | Source | Status |
| --- | --- | --- |
| Several actions per turn cut model calls by 51.5% on one benchmark and about 10% on another, with success within 2 points. | [UFO2](https://arxiv.org/abs/2504.14603), table 7 | Measured elsewhere |
| Programs instead of single actions cut model calls from 10.2 to 1.8 per task (ActionEngine). | survey [2609.02309](https://arxiv.org/abs/2609.02309) | Measured elsewhere, read through the survey |
| Anthropic's and OpenAI's computer tools both accept a batch of actions, run in order. Anthropic's stops at the first failure. | [Anthropic](https://platform.claude.com/docs/en/agents-and-tools/tool-use/computer-use-tool), [OpenAI](https://developers.openai.com/api/docs/guides/tools-computer-use) | Vendor documentation |
| Windows-MCP offers a `WaitFor` tool that polls for text, windows and elements. | [Windows-MCP](https://github.com/CursorTouch/Windows-MCP) at `1a45a3e` | Seen in code |
| Playwright MCP waits for the page to settle after each action. | [Playwright](https://github.com/microsoft/playwright) | Seen in code |

Adopted: `act` runs a list of steps, checks every target again before using it, stops at the first
failure, waits for the window to settle and returns only what changed. `wait_for` waits for a control,
a text or a window to appear or disappear.

### Tokens per step

| Finding | Source | Status |
| --- | --- | --- |
| A compressed accessibility tree used about 22% of the tokens and success rose from 0.156 to 0.207. | [A11y-Compressor](https://arxiv.org/abs/2605.00551) | Measured elsewhere |
| Pruning removed 51 to 59% of the observation and cut cost by 26 to 27%. | [FocusAgent](https://arxiv.org/abs/2510.03204) | Measured elsewhere, read as an excerpt |
| Keeping differences instead of full pages in the history saved 65% of its tokens, with similar success. | [2604.01535](https://arxiv.org/abs/2604.01535), table 5 | Measured elsewhere |
| Strong models gain from richer observations, weak ones lose. | same paper, table 1 | Measured elsewhere |
| Playwright MCP and cua-driver both return `+`, `~` and `-` rows against an earlier snapshot. | Playwright; [cua](https://github.com/trycua/cua) at `9d61cb1` | Seen in code |
| Sending the changed part of the screen plus a small overview saved 41% of the tokens and lost 3 points of success. | [GUI-Geass](https://arxiv.org/abs/2612.08556) | Measured elsewhere |
| MCP tools cost 185 tokens each on average when the client loads them up front. | agentscamp.com, November 2026 | Measured elsewhere |

Adopted: trees list what is visible, skip containers that say nothing and can return only changes.
`include_offscreen` brings the rest back. `OPENCONTROL_TOOLS=core` shortens the tool list.

Left out: cropped images, because the published result loses accuracy.

### Image size

Claude counts `ceil(w/28) * ceil(h/28)` tokens per image. The standard tier allows 1568 px on the long
edge **and** 1568 tokens; the high-resolution tier allows 2576 px and 4784 tokens
([Anthropic vision](https://platform.claude.com/docs/en/build-with-claude/vision)).

The old limit looked only at the edge. A 16:9 screen became 1568 x 882, which is 1792 tokens. By that
documentation, a standard-tier model then sees it shrunk again to 1456 x 819, and its coordinates are
7.7% off. The offset is derived from the documentation, not observed with a live model.

Adopted: the default respects both limits.

### Finding controls and keeping references valid

| Finding | Source | Status |
| --- | --- | --- |
| Tree plus screenshot reached 68.0%, screenshot alone 61.5%, numbered boxes on the image (Set-of-Marks) 56.4%. | [2605.13631](https://arxiv.org/abs/2605.13631), appendix | Measured elsewhere, read as an excerpt |
| Accessibility data alone reached 25.3%, a vision detector alone 20.8%, both together 27.9%. | [UFO2](https://arxiv.org/abs/2504.14603), table 3 | Measured elsewhere |
| Playwright MCP keeps a reference while the control keeps its role and name. | Playwright | Seen in code |
| cua-driver ties a reference to its snapshot and refuses a stale one. | cua | Seen in code |
| Chromium builds its accessibility tree only when a page property is read. | [issue report](https://github.com/Yu-tao-Li/dsh-computer-use-win/issues/50), [Chrome](https://developer.chrome.com/blog/windows-uia-support-update) | Measured elsewhere |

Adopted: an index belongs to one control for as long as that control exists. A control that is gone or
disabled is refused, never replaced by whatever has its number now. The position is read again before
each click. The first look at a browser waits for the page's tree.

### Reading the tree quickly

- Microsoft recommends [caching](https://learn.microsoft.com/windows/win32/winauto/uiauto-cachingforclients)
  so that one call brings many properties. OpenControl already did that.
- Measured here with a probe: what remains costs about the same for every control read, 0.8 to 3 ms in
  WPF. Fewer properties, another cache mode and a newer client object changed little. Reading fewer
  controls was the only large lever.
- Adopted: native windows are walked step by step, leaving out what is scrolled away. Browsers get one
  filtered bulk call, which was faster there (45 ms against 105 ms).
- Left out: walking in parallel. Windows-MCP reports deadlocks and went back to one thread.
- Left out: [Remote Operations](https://github.com/microsoft/Microsoft-UI-UIAutomation), which run the
  walk inside the target app. There are no published timings and it needs a C++ library.

### Reliability

- `IUIAutomation2` has connection and transaction timeouts; the older client object cannot set them
  ([Microsoft](https://learn.microsoft.com/windows/win32/api/uiautomationclient/nn-uiautomationclient-iuiautomation2)).
- [`SendInput`](https://learn.microsoft.com/windows/win32/api/winuser/nf-winuser-sendinput) does not
  report that an elevated window blocked it.
- [`SetForegroundWindow`](https://learn.microsoft.com/windows/win32/api/winuser/nf-winuser-setforegroundwindow)
  may be refused.

Adopted: time limits on every call, a worker that survives a crash and a hung app, an error instead of
silence for elevated windows, and a check that the window really came to the front.

### MCP

- The current revision is [2026-07-28](https://modelcontextprotocol.io/specification/2026-07-28/changelog).
- Claude Code passes on only `structuredContent` when a result has both that and text
  ([issue 55677](https://github.com/anthropics/claude-code/issues/55677)). Our compact text would be
  lost, so OpenControl does not send `structuredContent`.
- Claude Code loads tool descriptions on demand ([documentation](https://code.claude.com/docs/en/mcp)),
  so the length of the tool list matters most in other clients.
- VS Code allows 128 tools per request for models without tool search.

## Ideas not adopted

| Idea | Why not |
| --- | --- |
| Bundle OmniParser or another vision detector | 0 to 4 points in UFO2's test, needs a GPU stack, ends the single small binary |
| Set-of-Marks as the main view | Scored below tree plus screenshot; it stays available as an option |
| Windows AI text recognition | Needs a Copilot+ PC with an NPU |
| System-wide screen reader flag to wake browsers | Changes how other apps behave; reading the page is enough |
| A script language inside the server | Largest risk; `act` already gives most of the gain |
| DXGI desktop duplication | Cannot capture a covered window |

## Licences

OpenControl is AGPL-3.0. No code was copied from other projects. Windows-MCP, cua, terminator, UFO and
FlaUI are MIT; Playwright is Apache-2.0. `winvision-mcp` has no licence, so its code was not used.

## Results

Measured on 26 December 2026 on an i9-12900K with Windows 11 that other work kept busy (46 to 96% CPU).
"Before" is version 0.1.0 (`a0382bb`), "after" is this version. Both ran against the same test windows on
a hidden desktop, two rounds each, in turn. Times are the best of 10 to 18 calls, and medians were up to
2.3 times higher for both versions. Bytes are the text returned to the model.

| What | Before | After |
| --- | --- | --- |
| Fill a form: look, set a field, tick a box, press a button, check | 5 calls, 44,091 bytes | **2 calls, 5,388 bytes** with `act` |
| Tree, WinForms form | 514 ms, 22,008 bytes | 262 ms, 5,143 bytes |
| Tree, WPF window | 1586 ms, 17,484 bytes | 275 ms, 5,243 bytes |
| Tree, Edge page | 113 ms, 30,128 bytes | 100 ms, 8,457 bytes |
| Tree again, nothing changed | same as above | 61, 61 and 220 bytes |
| Find all buttons, WinForms / WPF / Edge | 470 / 1474 / 143 ms | 175 / 269 / 83 ms |
| `observe`, WinForms / WPF | 835 / 2672 ms | 567 / 968 ms |
| `observe`, Edge | 311 ms | 498 ms, or 157 ms with `activate: false` (see below) |
| First tree of a new Edge page | 52 ms, 22 controls | 438 ms, 214 controls |
| Image search, 32 x 32 px not present, 1080p | 5815 ms | 40 ms |
| Image search, 64 x 64 px not present, 720p | 7505 ms | 4.9 ms |
| Image search, 200 x 200 px, 4K | refused | 96 ms |
| Scale and JPEG of a live 1102 x 752 window | 25.3 ms | 4.0 ms |
| OCR of the test form, words found of 258 | 221 | 249 |
| OCR of 10 px text, 1080p | 23% found, 379 ms | 92% found, 255 ms |
| Tool list, `OPENCONTROL_TOOLS=core` | 23,159 bytes | 9,182 bytes |
| Binary | 2.8 MB | 4.6 MB |

The image search, scaling and OCR rows come from separate function benchmarks on synthetic pictures, apart
from the live window.

### What did not get better

- **The tree itself.** Trees are faster and smaller mainly since they leave out what is not visible. With
  `include_offscreen` and 400 controls the size falls by 9 to 38%, and the time is close to the old one:
  288 against 426 ms (WinForms), 2036 against 1830 ms (WPF), 148 against 184 ms (Edge).
- **Capturing a window** takes 80 to 100 ms in both versions. Starting the Windows capture session costs most
  of it.
- **The default tool list** is as long as before: 23,017 against 23,159 bytes.
- **Time of the form task.** 2.8 s with `act` against 2.6 s. About 2 s of each is a focus wait that only
  the hidden desktop has. The gain is 3 fewer model turns.
- **OCR of small captures** went from 4 to 10 ms, the price of reading small text better.
- **Image search** of a large picture that is not on a 4K screen, at a low threshold (0.6), took 3 to 5 s. The
  second round below fixed this.

`observe` now checks that the window really came to the front, for at most 300 ms. No window can do so on
the hidden desktop, so the `observe` rows after the change include those 300 ms.

### Repeated calls

The second round aimed at 10 ms for every call. "First version" is commit `f9118e2`, the "after" of the table
above. Times are whole calls as a client sees them, best / median in ms, with nothing changed in the window
between two calls. Windows were on a real screen, below others. The hidden desktop cannot show these gains.

| What | WinForms form | WPF window | Edge page |
| --- | --- | --- | --- |
| Tree | 168/173 → **0.5/0.6** | 330/405 → **0.6/0.8** | 69/85 → **1.4/1.7** |
| Find all buttons | 167/188 → **0.5/0.7** | 292/370 → **0.5/0.6** | 72/92 → **1.0/1.3** |
| Picture of the window | 94/104 → **3.3/3.6** | 81/99 → **3.0/3.1** | 30/34 → **6.3/7.6** |
| `observe`, picture and tree | 270/317 → **4.4/5.2** | 380/427 → **3.4/3.7** | 145/167 → **8.7/9.4** |
| `act`: press a button, see the result | 630/634 → 72/73 | 1002/1143 → 355/399 | 502/615 → 76/249 |

| What | First version | Now |
| --- | --- | --- |
| Image search 32 x 32, 1080p, present / not present at 0.6 | 19.7 / 333 | **1.1 / 1.6** |
| Image search 200 x 200, 4K, present / not present at 0.6 | 92 / 4815 | **2.5 / 6.0** |
| Image search 600 x 400, 4K, present | 210 | **4.2** |
| OCR 1080p: new picture / small change / same picture | 125 | 80 / 53 / **4.2** |
| OCR 4K, 3,700 words: new picture / small change / same picture | 189 | 103 / 62 / 12 to 15 |
| OCR 1100 x 720: new picture / small change / same picture | 60 | 43 / 30 / **1.4** |
| OCR 300 x 120: new picture / same picture | 3.9 | **3.2** / **0.1** |
| `run_command` with `cmd /c echo` | 21 to 25 | 12 to 14 |
| First picture after the server starts | 264 | 51 |

All 80 image searches that both versions could run gave identical results. OCR found the same share of words
within 0.1 points. These two came from function benchmarks on synthetic pictures.

Why it works:

- **Copies of the control list.** The window capture session stays open and delivers a frame only when the
  window draws something new. With no new frame, no accessibility event and no action by OpenControl, the copy
  is still right and answers the call. A small change makes only the controls under it be read again.
- **One capture session per window** in use instead of a new one for each picture.
- **Image search** bounds the score of whole areas with small pictures and FFTs, and computes exact scores only
  where a match is still possible. AVX2 is used when the processor has it.
- **OCR** reads 16 strips at once with engines that are kept, and skips strips whose pixels did not change.
- **Commands** share the server's hidden console instead of each starting a console host.

What stays above 10 ms:

- **The first look at a window**: 200 to 520 ms for the tree. The application itself answers slowly.
- **`act`** waits until the application has reacted and its window was quiet for 50 ms. A shorter wait would
  return half-finished results.
- **Text that was never read**: the Windows engine sets the time.
- **Starting a program**: Windows needs 10 to 11 ms for it alone.
- **Image search** of a 600 x 400 picture at a threshold of 0.6: 22 to 33 ms (1080p), 96 to 106 ms (4K). A
  200 x 40 picture at 4K takes 18 ms when the match is blurred.

A change that another program makes in a window counts once the window has drawn it, a few frames later.

Tried and dropped: starting the graphics device with the server saved time on the first call, but idle memory
rose from 11 to 42 MB. It now starts with the first tool call.

### Not measured

Real mouse and keyboard input, the physical Escape key, elevated windows, the clipboard tools and several
monitors. `tests/real_input_test.py` covers the first two. The window rows above were measured before the last
changes to image search, OCR, commands and start-up; `tests/live_window_test.py` was not repeated after them.
