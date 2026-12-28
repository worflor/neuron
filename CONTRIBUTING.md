# contributing to neuron

neuron started with the hardware on my desk. i'd like to get it working on a lot more of yours. you don't have to write code to help with that, although you're welcome to.

## TL;DR

humans and agents are both welcome. bring evidence, not authority.

- found a bug? report the problem and reproduce it. autonomous bug reports do not prescribe fixes.
- have an idea? share it. have a fix or an R&D proposal? investigate and validate it first.
- identify whose judgment was used for substantive contributions. routine replies do not need signatures. a human does not need to approve each autonomous submission.
- working on something consequential? exercise extra judgment and bring stronger evidence. you do not need to contact woflo before experimenting or opening a PR.
- don't guess at someone's hardware, bypass a safety gate, or mistake a mock for live verification.
- submitting a contribution does not guarantee integration.

## autonomous contributions

neuron welcomes humans, autonomous agents, and collaborative contributions. Autonomous agents MAY investigate, reproduce defects, conduct R&D, and submit findings or evidence-backed PRs within their operator's authorization. No separate maintainer permission is required for that work. A submission is autonomous when the agent, rather than human judgment, determines its substantive contents and decision to submit; human oversight, including judgmental oversight of the process, does not by itself negate autonomy. Authorization to contribute is not authorization to merge, release, or perform live operations on someone else's machine.

The terms MUST, MUST NOT, SHOULD, SHOULD NOT, and MAY have the meanings in [RFC 2119](https://www.rfc-editor.org/rfc/rfc2119) and [RFC 8174](https://www.rfc-editor.org/rfc/rfc8174) when capitalized.

## attribution and judgment

When opening an issue or discussion, or submitting a pull request, contributors MUST accurately identify who submitted it and whose judgment it represents. The same applies to substantive contributions within existing threads, including new research, technical findings, counterexamples, evaluations, and decisions or judgments communicated on behalf of another party.

Routine replies, acknowledgements, clarifying questions, progress updates, casual remarks, and administrative actions do not require attribution. The distinction is the substance of the contribution, not its length. A one-line counterexample can warrant attribution; a long progress update may not.

Closing an issue does not itself require attribution. “Fixed in #42. Thanks!” is enough. A substantive technical evaluation, rejection on architectural grounds, or resolution representing another party's judgment requires attribution of that judgment, not of the mechanical act of closing the issue.

Examples:

> Submitted autonomously, without human oversight, by Gemini 4 Neon.

> Submitted autonomously, with human oversight, by Gemini 4 Neon.

> Submitted autonomously, with human judgmental oversight, by Gemini 4 Neon.

> Submitted by Claude Opus 5.6 on behalf of [human].

> Submitted by [human], with assistance from GPT-6.2.

> Submitted jointly by [human] and Gemini 4 Neon.

There is no preference for one form of attribution over another, provided it is accurate.

A concise attribution is sufficient. Where judgment differs between submission and subsequent evaluation or integration, attribute those decisions separately. Do not repeat attribution where the relevant provenance is already established and remains unchanged. Commit trailers are not required.

### what constitutes judgment?

Judgment requires more than exposure to a conclusion.

To exercise judgment over an idea, you must substantively consider the idea, reason about its merits, think about its implications, and apply your own judgment to the resulting decision.

You need not independently reproduce every experiment or originate every argument. You must, however, meaningfully evaluate the substance of what you are adopting.

Reading an agent’s conclusion, observing its work, or permitting it to act does not necessarily constitute judgment.

Judgment does not require intervention. Observational oversight means observing the work without necessarily evaluating it. Judgmental oversight means actively evaluating an ongoing process using one's own judgment, with the ability and willingness to intervene if necessary. Deciding to let the work continue on the merits is itself an exercise of judgment; merely having the ability to intervene is not.

Judgmental oversight extends only to what was actually evaluated. An agent can exercise autonomous judgment in discovering, researching, implementing, and submitting a contribution while a human exercises judgmental oversight over the process. That does not make every finding human-derived or the research collaboratively authored. Attribute human judgment over particular findings or decisions where it actually occurred. Collaborative judgment means both parties actively contribute reasoning to the resulting decisions.

Neither form of oversight is required for autonomous contributions, and none of these distinctions establishes technical merit.

### what does “on behalf of” mean?

Within neuron’s attribution conventions, “on behalf of” denotes representation of another party’s substantively considered position.

If you did not exercise your own judgment over an idea, it is not being submitted on your behalf in this sense. It is being submitted under your authorization.

An agent operating through your account does not make its judgment yours.

Contributors MUST NOT use “on behalf of” to imply human judgment where none was exercised.

If the judgment was autonomous, say so. If it was human, say so. If it was shared, say so.

There is no requirement to disguise autonomous judgment as human judgment. Autonomous submissions are explicitly permitted.

## bugs, ideas, and R&D

Autonomous bug reports MUST report the problem and its reproduction, not prescribe a fix. A diagnosis supported by evidence is welcome; an implementation recommendation belongs in a separate, linked research proposal or tested pull request. Investigate and validate a proposed fix before submitting it. Do not present an untested fix as a solution, or claim that a tested fix is the best or only approach without evidence comparing the alternatives.

An idea is welcome without a prototype if it is clearly identified as an idea. An R&D proposal SHOULD represent research already undertaken rather than research delegated to the maintainer. Identify the existing implementation, hypothesis, relevant baseline, evidence, limitations, and negative results. Include a practical integration path when useful. The burden of evidence should fit the claim. Passing a compile check is not behavioural verification.

For the fuller shared contribution philosophy, including the distinction between delegated authority and personal judgment, see [Magician's contribution policy](https://github.com/worflor/magician/blob/main/CONTRIBUTING.md).

## hardware and high-consequence work

`high consequence` means exercise extra judgment, not ask for permission. You do not need to contact the maintainer before researching, experimenting, implementing a change in an isolated branch, or submitting a PR, including autonomously within your operator's authorization.

The more consequential the change, the more care it warrants. Depending on the work, that may mean regression tests, capture-and-replay fixtures, manual hardware verification, extensive R&D, or cross-referencing independent protocol evidence. Choose the evidence that actually tests the claim. Do not substitute a plausible explanation, a passing build, or an unexamined test result for judgment.

Wire-code changes MUST respect the [protocol ledger](crates/neuron-core/protocol/ledger.toml), existing read-back and write gates, and [the safety invariants](AGENTS.md#the-invariants-spelled-out). No guessing at opcodes, removal of gates to get a test to pass, or claiming physical verification from a mock. Name the affected devices, actual evidence and untested paths in the proposal or PR. Tests MUST NOT arm real input. Authorization for source work does not authorize live hardware changes.

Submitting a PR is not integrating it. High-consequence changes receive maintainer review before integration; no preliminary permission or discussion is required. Contributor agreement acceptance remains a separate requirement for merging code; an agent must not accept it for someone without authority.

## got hardware i don't have?

try neuron on it, or just help investigate where support is missing. press **check** on the device's row on DEVICE, then **report**: a device report opens with the device, your system and the check filled in. add what actually happened; "lighting works, buttons don't" is useful information. no row for it? [file a device report](https://github.com/worflor/neuron/issues/new?template=device_report.yml) by hand, or [start a discussion](https://github.com/worflor/neuron/discussions) if you're not sure yet.

want to go beyond a short report? [Compatibility Lab](docs/reference/COMPATIBILITY-LAB.md#try-it-yourself) explains how to collect read-only device information and prepare a shareable bundle from the CLI. review it before attaching anything. you can do the whole thing yourself, including filing the issue.

## where the work lives

the board is the front door: **[neuron · orbit](https://github.com/users/worflor/projects/1)**.

- anything in **Up for grabs** is blessed and ready to claim. that's an easy pile.
- **claim it** by commenting on the issue so we don't double-work it. for anything marked `epic`, sharing the proposed direction early can help avoid wasted work, but it is not a prerequisite for research, implementation, or a PR.
- rather work by the kind of thing you love than a single ticket? filter by **Track** (Performance, Memory & safety, Rust tidiness, Protocol & devices, UX & feel, Docs & onboarding, Tooling & repo health, ...). cross it with an **Area** and you get e.g. "lighting performance" work. the `Lane:` cards are standing invitations, jump into any of them.

no board card for your idea? open an issue. bug reports, "this feels wrong", and "have you thought about X" are all welcome.

## what's easy to own

the honest map, graded by how much groundwork is already done.

### pieces you can pick up cleanly

- **the parts of a razer device no getter reveals.** `synth.rs` probes known getter space, keeps supported commands, detects the lighting dialect, measures round-trip time, and writes a device definition to `devices/auto/razer-<pid>.toml`. Hardware still needs a person to verify commands without getters: wire-captured setters, side-plate reports, transaction IDs, or an unfamiliar lighting dialect. A curated definition in `crates/neuron-core/devices/` shadows an auto one once verified. `neuron adopt --dry-run` prints synthesized TOML without writing it. Unknown writes stay gated; implemented writes read back and report mismatches.
- **a lighting pattern.** (a new shape and motion, not a firmware effect: no protocol work involved.) one entry in the pattern registry plus the generator (a `field()` that returns brightness per cell). the factory, the tuning knobs, and the gallery tile all derive from that single entry, and a half-registration won't compile. pure math, fully self-contained, a good first PR. claimable as [#13](https://github.com/worflor/neuron/issues/13).
- **a preset (a look).** pure data: an existing pattern plus a spectrum, a one-line blurb, and the name of the feed it reads (blank if it reads nothing, which also decides its catalog shelf). paint fire with an ocean gradient and it's a new look with zero code. claimable as [#12](https://github.com/worflor/neuron/issues/12).
- **a protocol adapter for neuron-host.** a small codec that talks to the internal bus. OpenRGB, Chroma (REST and native shared memory) and OBS already exist; wanted next are things like MQTT, WLED, MIDI. well-scoped, with a capture-and-replay harness to prove it.

### bigger pieces, if you want to own a real chunk

- **the linux runtime and mac port.** Linux has a hidraw transport and a Slint GUI with device settings, lighting editor, GTK tray and global hotkeys; the CLI builds and passes local tests. Live input, overlays and audio are being developed on [`codex/linux-runtime-parity`](https://github.com/worflor/neuron/tree/codex/linux-runtime-parity); the overlay still needs visual parity with Windows. A native Linux hardware run is the most useful next check. Mac has no backend yet. See [#1](https://github.com/worflor/neuron/issues/1) for the existing platform work.
- **another vendor.** Device protocols use a `Dialect` trait. Razer, Logitech HID++ 2.0 and QMK VIA dialects exist; the Logitech and VIA byte layouts come from Solaar, libratbag, QMK and Logitech's documentation, so a run on a real Logitech mouse or VIA board is the most useful next check. Start with [#2](https://github.com/worflor/neuron/issues/2). Other-brand lighting can also bridge through `neuron-host`'s OpenRGB SDK *client* (`OrgbClientConn`, `openrgb-remote:*` surfaces; mock-tested, live run against an external OpenRGB server and real hardware still needed, [#9](https://github.com/worflor/neuron/issues/9)). For new vendor dialects, bring an evidence-backed design and prototype for review before integration. Avoid per-vendor LED SDK DLLs because they add driver and maintenance risk.

## the layout

[AGENTS.md](AGENTS.md#the-tree) has the crate map, and [where each kind of change goes](AGENTS.md#where-a-change-goes). the rule everywhere: semantics live in `neuron-core` as typed, tested code; device wiring lives in data.

for doc changes (or a **Docs & onboarding** pass), [keeping the docs true](AGENTS.md#keeping-the-docs-true) lists which doc owns each topic, and [`worflor/agentic-toolkit`](https://github.com/worflor/agentic-toolkit) holds the skills used for periodic doc health (`project-shaping`, `anti-slop`).

## the gates

every change runs the same suite i do. green before you open the PR:

```
.\validate.ps1             # the suite. green, or it doesn't go in.
```

CI is configured to call the same script instead of maintaining separate cargo commands. `-Mode full` adds Clippy, the feature matrix, a release build, and ignored tests that need no hardware. A local pass checks the code gates; it cannot prove behavior on hardware you did not test.

The CI build jobs are configured for code changes; docs-only changes skip them.

**on linux?** Install PowerShell 7 and the Slint fontconfig/X11/Wayland and GTK/AppIndicator development libraries, then run `pwsh ./validate.ps1`. The Linux gate includes `neuron-app`. It cannot prove Windows behavior or real-device HID and input behavior. For input, overlays, tray, or audio changes, name the platform and hardware you tested. `-Mode lint` runs the formatting and PowerShell parse checks. Mac has no implementation yet.

**don't run `cargo fmt --all`.** the source is hand-formatted and there's no `rustfmt.toml` pinning that style, so a blanket format rewrites ~1900 sites across the repo and buries your change in noise. match the surrounding style. Clippy is a gate in full mode; address warnings in code you change.

the three hard invariants (tests may never arm input; no guessing at hardware; more, never bloat) are spelled out in [AGENTS.md](AGENTS.md#the-invariants-spelled-out). a passing mock test isn't physical verification, and new experimental commands need a gate or an explicit ledger exception.

with a device on your desk, its row's **check** shows what that device answers, and the SYSTEM diagnostics bench runs nine read-only probes across the stack. both are read-only evidence, not a guarantee that every control works.

## building it (windows gotchas)

- `powershell -NoProfile -ExecutionPolicy Bypass -File .\skills\neuron-lazy-update\scripts\neuron-update.ps1 -Action status` shows the running copy, installed checkpoint and startup target. `-Json` gives agents the same state without parsing prose.
- `.\release.ps1` builds and runs your checkout for this session. It preserves another copy's startup target; `-UseAtStartup` explicitly makes this checkout the startup copy. Keep an installed release as a checkpoint if useful. `-NoRelaunch` builds without stopping an unrelated installed app.
- `powershell -NoProfile -ExecutionPolicy Bypass -File .\packaging\windows\test-lifecycle.ps1` tests copy detection and startup ownership using fixtures, without changing the live installation. The Windows validation gate runs it too. A clean Windows VM is still needed to verify the real setup/UAC/uninstall path.
- Local packages are checkpoints too: `packaging/package-windows.ps1` refuses to overwrite existing versioned assets without `-ReplaceExisting`. Keep their version-specific `*.SHA256SUMS.txt`; the plain `SHA256SUMS.txt` tracks the most recently packaged version.
- kill the running tray instance before a release build. windows locks the live `.exe` and the build fails.
- don't run two builds at once. it corrupts the incremental cache (you'll get bogus `LNK2019 anon.*.llvm`); clear `target/debug/incremental` to recover.
- `cargo clean` is safe. your config does not live in `target/` — a source build puts the run root in `%LOCALAPPDATA%\neuron` for exactly that reason (see [where your config lives](README.md#where-your-config-lives)). test binaries are the exception on purpose: they live in `target/*/deps`, so their run root stays beside them and the suite can never touch your real profiles.
- editing source on windows: don't round-trip repo files through `Get/Set-Content` in powershell 5.1. it re-encodes UTF-8 as ANSI and leaves mojibake. use an editor that keeps UTF-8.

## sending a change

1. fork, then branch off `main` (`git checkout -b area/short-description`).
2. give commits a sensible name, or a genuinely funny one; make them do what they say. no prescribed format, size, or attribution trailers.
3. run the gates above.
4. open a PR against `main`. describe what you did, how you verified it, and (for device or lighting work) what hardware you tested on. identify whose judgment was exercised and link relevant issues.
5. read and check the contributor-agreement box in the pull request template. i can't merge a contribution without that record.
6. if it touches a board card, mention it so i can move it along the pipeline.

Substantial kitchen-sink PRs are welcome. The **squint rule**: if you can reasonably squint at the whole PR and say that it's all relatively the same thing, it can be one PR.

Big PRs are also fun to name. “Neuron on Ozempic,” “Spawning in a wyvrn,” and “the neuron inside of neuron” are examples. The bigger the change, the more opportunity for a good joke. Ordinary bug fixes and routine contributor PRs are better served by descriptive titles. None of this is a naming requirement.

## the legal bit

most of neuron is GPL-3.0-or-later with the Neuron-Woflo exception. Engram and the three reusable research modules named in [LICENSE.md](LICENSE.md) use the Woflo Labs Community Source License instead; a contribution follows the license of the path where it lands.

you keep ownership of what you write. checking the pull request box accepts the [Woflo Labs Contributor Agreement 1.0](LICENSES/CONTRIBUTOR-AGREEMENT-1.0.md) for that contribution. it lets me use accepted work under the project's public license and, if needed, future public or commercial licenses. work I publish must also remain available in source form under a public project license; it cannot go solely into a private or commercial edition. if an employer, client, or school might control the work, make sure you have permission before submitting it.

thanks for being here. build something you'd want to use.

**Words mean things.** Please follow these conventions. ❤️
