# Streaming completion contract

Preview length and acceptance length are separate. Ghost mode renders the entire
currently authorized prefix, in both Visual and Source. Later
native deltas grow that preview. A word acceptance inserts one exact prefix;
it must neither hide the remaining preview nor stop its stream. Visual parses
inline Markdown through the same ProseMirror schema used by the manuscript, so
marks such as `**bold**` render as marks and serialize back to the exact Markdown.
Source owns multiline Markdown.

Loompad suppresses inline Ghost and shows eight exact token edges while Option
is held. Physical ESDF/IJKL keys choose the current eight slots. Each action
inserts only that token's bytes; published slots remain immutable. The overlay
does not resize or write to the manuscript. Native sampling excludes special,
undecodable and control pieces (Source permits tab and newline). Subwords and
leading whitespace remain intact.

Acceptance freezes the already-authorized bytes and identities, not the length
of future output. A retained run may append under a new presentation identity
only if its entire old text remains an exact prefix. It may not rewrite, truncate,
reuse an old presentation identity, revive a retired policy, or update an obsolete
session. Do not change authority while an insertion is pending. Unconsume removes
only the exact last accepted chunk; ordinary editor undo remains a different action.
In Source, Command-Z (Control-Z where applicable) and redo use the native textarea
history, including accepted completion text. Option/Alt-Left is the exact completion
reversal; undo does not restore completion authority or regenerate its ghost.

A matching presentation key is insufficient evidence of a rendered preview.
The actual connected, visible DOM text must equal the authorized prefix before
inline acceptance. Offscreen-caret, focus, composition, canonical Markdown,
model, document, revision and family checks remain in force. These establish the
editor and candidate identity; they do not review generated content. Autocomplete
does not score, qualify or reject completed prose, salvage a prefix, rotate to a
sibling, or request a replacement family after generation. Visual sends the whole
sampler-authorized candidate directly through the manuscript's ProseMirror parser.
Any content that must never reach that parser must be masked or rejected by the
native sampler before emission.

## Executable regressions

The normal frontend unit suite includes `completionStreaming.test.ts`. It exercises
production controller transitions for append-after-acceptance, immutable prior
bytes, exact unconsume, stale sessions, pending insertions and retired policies.

The normal WebKit suite includes `completionController.browser.test.ts`,
`editorInteractions.browser.test.ts`, and `loompadStreaming.browser.test.ts`.
They must assert actual DOM text from multiple successive multiword frames,
not a status label or the length of a hidden candidate. Controller/editor fixtures
are component evidence, never native inference evidence. Harness counters count
regeneration intents, not backend generation runs.

Mount the real editor and establish its caret before admitting a fixture family.
Assert that the displayed stream is bound to a controller session and that each
transport update actually changes that session. Revoking a scope must retire
both its session and its fixture source; fallback text must not mask a missing
session or resurrect a revoked run. Keep DOM locators aligned with the complete
preview, and include missing-text, stale-key and offscreen negative witnesses.

Before changing these expectations, reproduce the intended defect. A one-word
render cap, a blocked accepted stream, and acceptance of truncated DOM text must
each fail their corresponding browser/controller regression. Do not replace the
full-prefix expectation with a first-word expectation to make a build green.

## Automatic candidate admission

`automatic_v3` opts into the native `distinct_plain_text_v3` first-word policy.
The native worker withholds each proposal until it has both a complete lexical
first word and proof that its leading non-whitespace bytes are not a completed
angle-bracket markup construct. A completed markup-led proposal is recorded as
`disallowed_prefix`, charged to the immutable attempt ledger, discarded before
emission, and retried from the exact prompt with the policy's deterministic retry
seed. Incomplete markup remains withheld. The existing token and attempt bounds
still fail closed; exhaustion never releases rejected bytes.

`automatic_v2` remains unchanged for receipt compatibility. Automatic V3 cannot
fall back to a server path that cannot return the native admission evidence.

## Native promotion boundary

A clean build, four completed runs, events, Metal initialization and green
component tests do not satisfy writing acceptance. Run the pinned artifact and
approved model through both Visual and Source journeys, including a real
pre-terminal rendered prefix, further streaming growth, unchanged-manuscript
cycling, stable Loompad mappings, exact acceptance/unconsume/undo, stale-scope
invalidation, joined active-work shutdown and same-project relaunch.

Do not waive a failed pre-terminal witness by renaming it an overly strict smoke.
A failed or unavailable native journey blocks product acceptance and promotion.
Preserve its raw observations. The receipt must distinguish generation, frontend
projection, rendered visibility and byte correlation, and identify the exact
source tree, executable and model actually exercised.

## Speculation budget

The transient tree expands breadth first through three edges: 8 current choices,
64 grandchildren and 512 great-grandchildren (73 native evaluations, 584 edges).
The current path always outranks sibling work. Exact matching typing follows
cached ancestry; other edits, caret moves and scope changes start a new root.
Only one bounded native node is in flight. Two bounded checkpoints retain the
root and its stable typing prefix, rather than hundreds of native model states.
Full lookahead is opportunistic, never a prerequisite for current choices.

`completionTree.test.ts`, `tokenTree.browser.test.ts` and the real-App Visual
and Source cases in `appCompletion.browser.test.ts` cover path growth, exact
rendered key mappings, typing, reversal and stale state. The ignored native
hybrid-tree regression supplies actual model/checkpoint evidence separately.

Visual automatic V5 masks every non-EOG vocabulary token whose decoded piece
contains an ASCII control byte, including tab, CR, LF, NUL and DEL, before every
sampler draw. Non-EOG control, user-defined, unknown and unused vocabulary tokens,
and undecodable pieces, are masked by the same rule. The sorted mask is
part of the immutable native evidence, and receipt validation rejects any masked
token in an attempt or admitted output. Inline Markdown punctuation remains
eligible. The earlier leading-markup proposal gate still runs before emission;
numeric prose and literal `<3 forever` remain eligible. Source uses its existing
automatic V2 policy and retains multiline Markdown. V3 and V4 records keep their
original policy semantics. The captured editor mode fixes the request policy
across an uncertain-command retry.

Loompad tree nodes are transient local inference, not durable Ghost families.
Only explicit accepted edges enter normal manuscript edit/save history.
