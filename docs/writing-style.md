# Documentation maintenance and writing style

These rules govern maintained documentation, plans, commit messages, PR and
issue drafts, code comments, operator diagnostics, handoff notes, and
MCP-facing text sent to calling agents (endpoint instructions, tool and
parameter descriptions, tool-call result notes and hints, and MCP errors).
For MCP-facing conventions and inclusion criteria, follow
[tool documentation](agent-sources.md#tool-documentation) alongside this
guide, [AGENTS.md](../AGENTS.md), and
[the independent review workflow](workflows/review.md).

## Maintain current documentation

- **Human-facing vs. reference guides:** These writing-style rules apply to
  all maintained documentation (both internal reference guides and human-facing
  guides). [README.md](../README.md),
  [README_ADVANCED.md](../README_ADVANCED.md),
  [CONTRIBUTING.md](../CONTRIBUTING.md), `docs/usage/*`,
  [examples/README.md](../examples/README.md), and
  [docs/public-swap-demo.md](public-swap-demo.md) are human-facing guides and
  carry an additional audience boundary: they must stay readable without
  implementation context. Keep them task-oriented, short-paragraphed, and free
  of misplaced reference detail, unexplained jargon, internal Rust symbols,
  agent-directed execution workflows, and test or probe narratives (user- and
  contributor-facing CLI subcommands and `make` targets remain appropriate
  where readers run them). Every human-facing section serves one purpose:
  explain what a reader chooses, why it matters, and what to do next, and link
  to the owning reference guide for exact contracts and edge cases.
- **Tool rules placement:** Keep tool requirements, usage rules, and recovery
  directives in MCP-facing instructions and tool descriptions rather than human
  guides, because calling agents read MCP tool metadata and manual operator
  workarounds drift out of date. Human guides describe those rules rather than
  telling operators to work around routine tool requirements manually;
  point-of-action security warnings (such as prompt-injection risks on
  irreversible cryptocurrency transfers) remain permitted.
- **Single ownership and in-place updates:** Maintained guides, example and
  deployment READMEs, and provider caveat files describe current behavior,
  support boundaries, and durable limits. Consult
  [the documentation index](README.md) and
  [AGENTS.md](../AGENTS.md#guides-and-references) to locate the owning document,
  update the owning section in place, and remove superseded claims.
  - Place each rule, caveat, and detail once in its owning section, integrated
    into the surrounding structure, and link from elsewhere (a brief safety
    reminder linking to the owning section is fine at the point of action).
  - Never append new topics to the bottom of a file or under an unrelated
    heading (readers miss them when looking under the owning topic), never
    duplicate reference tables across two guides (duplicated copies diverge),
    and keep test notes in verification sections rather than operator setup
    sections. When a policy, feature flag, or schema changes, search across all
    maintained docs to remove every stale copy in the same change.
  - **No aspirational rule drift:** When adding or tightening repository rules,
    include the code, test, and documentation updates needed for compliance
    before landing (or track a genuinely scoped deferral in an active or
    deferred plan per [Keep guides current, not backlogs](#maintain-current-documentation))
    so documented rules remain trustworthy contracts rather than accumulating
    unenforced expectations. Never mask known defects behind workarounds
    instead of fixing or explicitly tracking them.
- **State intent for rule restrictions and exceptions:** Every owning rule
  document must state the intent of each restriction, prohibition, or exception
  inline (what risk, invariant, or operational constraint it addresses) so
  contributors and reviewers apply the rule faithfully instead of mechanically
  over- or under-enforcing it. Compact summary bullets in
  [AGENTS.md](../AGENTS.md) may state concise inline intent or link directly to
  the owning section so `AGENTS.md` stays within its 24,000-character
  strict-ASCII prompt budget enforced by
  [test_agents_md.py](../scripts/tests/test_agents_md.py).
- **No journals, archives, or test-internal narration:** Keep changelogs, dated
  test journals, probe or sample narratives, "what was true before" histories,
  "initially", "later", and "retested" sequences, and retired plan phase or
  checkpoint codes out of permanent docs.
  - Summarize testing contracts, boundaries, and entrypoints rather than
    narrating individual unit tests' internal mocks, semaphores, or assertion
    order; test internals change frequently and obscure the stable contract
    being verified (test source files own their own mechanics).
  - Git history and ignored `target/` or private external storage carry
    chronology and generated metrics or reports; active plans carry unfinished
    decisions and evidence, and completed plans yield maintained guidance plus
    focused unfinished work. Do not create implemented-plan archives or dated
    handoff docs (completed plans retained at the user's request stay marked as
    references).
  - Runtime sequencing (such as "first use activates X; a later
    replacement...") and factual dates (data-as-of dates, legal dates, version
    or commit pins, and captured-evidence identifiers) remain valid where they
    explain a current fact.
- **Provider caveats and examples:**
  [providers/CAVEATS.md](../providers/CAVEATS.md) states each provider's
  current support boundary and open uncertainty, not the probes that discovered
  it; shared contracts may use cross-provider sections. Keep
  deployment-specific selections, exclusions, and curated alternatives in the
  example guide with a brief justification linking to the owning caveat rather
  than restating the full contract in both places.
- **Keep guides current, not backlogs:** Track accepted unfinished findings in
  an active or deferred plan with a concrete next action and acceptance
  criteria. Maintained guides state current behavior and limitations, linking
  to a plan only when work is genuinely scheduled. Document why a rejected
  proposal was declined instead of adding perpetual revisit notes.
- **Qualification status and financial evidence during cleanup:** Preserve
  concise, attributable qualification status (version or source pin, platform,
  checks establishing the contract, missing coverage, and limits), and store
  generated reports, audit inventories, metrics, and private financial ledgers
  in ignored local paths (such as `target/`) or private external storage.
  Documentation or Git cleanup never alters or deletes private financial
  ledgers and never permits replaying past spending: move qualification
  evidence to its owning private report before removing narrative detail from
  maintained docs.
- **Revising documentation:** Preserve current procedures, recovery steps,
  error conditions, security and financial boundaries, and qualification limits
  while removing superseded or redundant detail.
  - When condensing prose, do not merge distinct commands, flags, output modes
    (such as `--json` vs. text), failure behaviors, or example deployments into
    one generalized claim that blurs their differences. Keep every documented
    command runnable (including required flags and environment variables such
    as `--ignored`, `--run`, or `--network-config`).
  - Verify factual claims, dates, version or commit pins, and outbound local
    links and heading anchors against the implementation, pinned dependencies,
    and downstream checkouts in `reference_repos/` when present, and run
    `git diff --check`.
  - Before renaming headings, editing code blocks, or changing config keys or
    diagnostic wording, check existing consumers, including inbound links,
    tests asserting exact keys or error codes, scripts, `reference_repos/`, and
    TOML `guidance` anchors.

## Writing style

- Write directly in plain English for human readers, using consistent
  terminology for the same concept within a document or diagnostic (do not
  overload a domain term with conflicting meanings), and be concrete at the
  reader's level of detail. State the behavior, setting, command, or failure
  mode directly rather than using vague shorthand, invented jargon, or
  bureaucratic pseudo-legal framing (for example, "the affected operation",
  "captured policy eligibility", "historical completion authority", "truthful
  current behavior", or "does not certify the candidate").
  - Say what the code does ("does not retry", "rejects the replacement",
    "requires confirmation"), reserving terms such as "authority", "claim", and
    "proof" for concrete financial, cryptographic, or protocol mechanisms
    (plain-English phrases such as "security claim", "factual claim", or
    "outdated claim" remain fine when referring to a stated guarantee).
  - Use file paths, function names, and implementation details in commit
    bodies, code comments, and maintainer docs where they clarify the change,
    without turning prose into pseudocode.
- State what a feature does rather than adding repeated negative disclaimers
  about what it does not do or does not prove. State a shared scope limit or
  qualification boundary once at the top of a document or section rather than
  repeating the same boilerplate caveat after every subsection or list item.
  Only add inline caveats that prevent a concrete misunderstanding or safety
  mistake.
- Keep internal process chronology terms (such as review rounds, cleanup
  passes, replay branches, or plan phases) out of all maintained documentation
  (both internal and human-facing), MCP-facing text, code comments, commit
  messages, and upstream PR and issue drafts, because process chronology loses
  meaning once a change merges and obscures current contracts (carve-outs:
  `docs/workflows/`, active plans, plan-lifecycle commits, and workflow or
  planning pointers in `AGENTS.md`, `docs/README.md`, and
  `docs/writing-style.md`). Keep internal testing-status labels (such as
  `qualified`, `unqualified`, `sampled`, `live-verified`, or internal
  qualification sweeps) out of MCP-facing text, general operator setup guides,
  code comments, commit messages, and upstream PR and issue drafts, because
  they describe internal test campaigns rather than runtime behavior (they
  remain valid in `docs/testing.md`, `tests/live/`, `docs/public-swap-demo.md`,
  `CONTRIBUTING.md` verification limits, and internal reference guides that
  state qualification boundaries). Keep opaque audit or review finding
  identifiers (for example, `F9`) out of all permanent docs, MCP-facing text,
  code comments, commit messages, and upstream PR and issue drafts, because
  they lose all meaning to calling agents, operators, and future maintainers
  once the review thread or plan is gone.
- Omit filler qualifiers (`"ordinary"`, `"applicable"`, `"disposable"`,
  `"harmless"`, `"affected"`, `"actual"`, `"deliberate"`, `"relevant"`,
  `"truthful"`, `"honest"`, `"usable"`, `"real"`) that add ambiguity without
  distinguishing concrete behavior. Use distinguishing adjectives (`"selected"`,
  `"configured"`, `"native"`, `"existing"`, `"matching"`, `"explicit"`,
  `"saved"`, `"current"`, `"authored"`, `"retained"`) only when they separate
  two concrete cases in context (such as a `retained` wallet role, a
  `configured` value vs. a built-in default, or `native` ZEC vs. a foreign
  asset).
- Write complete, grammatical sentences with articles (`a`, `an`, `the`) and
  clear active subjects. Avoid clipped telegram-style prose, dangling modifiers
  (write "`x402_treazury` refuses the route rather than raising the ceiling",
  not "the route is refused rather than raising the ceiling"), and `+` used as a
  prose conjunction (write `and` or `with`).
- Do not stack nouns or modifiers into dense noun-chains (such as "managed
  wallet funding recovery qualification check" or "deferred catalog startup
  policy enforcement") that obscure which word modifies which; break them into
  clear subject-verb clauses.
- Do not pack multiple concepts into slash-joined compounds (such as
  "balance/quote/swap/claim reconciliation", "policy/credential/storage
  validation", or "refund/retry", "source/listener", "outage/recovery") that
  blur whether items are alternatives, combinations, or separate failure modes.
  Spell out separate items with commas and conjunctions, or split them into
  bullets. Reserve slashes for file paths, URLs, `owner/repo` names, and
  standard protocol or identifier forms such as `HTTP(S)`, `UID/GID`, or
  `IPv4/IPv6`.
- Keep paragraphs short (generally 1-4 sentences, one idea per paragraph) and
  keep Markdown table cells concise as rendered (a short phrase, 1-2 sentences,
  or 1-4 primary links per index cell -- never multi-paragraph walls of text).
  Break multi-part details, options, and edge cases into headings, tables, or
  bulleted lists with clear lead-ins.
- Always use the Oxford (serial) comma (`a, b, and c`) to prevent grouping
  ambiguity in lists.
- Use plain ASCII punctuation and symbols instead of Unicode special
  characters so docs, diffs, terminals, and logs stay portable and searchable
  without encoding or copy-paste issues. Avoid curly quotes, em and en dashes,
  ellipses, arrows, multiplication signs, box-drawing characters, and
  decorative symbols; use ASCII equivalents such as `"`, `'`, `-`, `--`, `...`,
  `->`, `x`, and ASCII diagrams instead. Exceptions are non-English text,
  English loanwords that keep their diacritics (such as "protégé"), and
  verbatim quotes of external text or UI literals.
- Enforce clear tense boundaries:
  - Maintained docs, READMEs, and code comments describe **current** behavior
    in present tense. Do not narrate prior code states, how the code evolved,
    or investigation chronology (concrete upgrade or migration steps and
    factual provenance such as version pins or submission dates remain valid
    where they help readers).
  - Commit messages and PR descriptions state the prior bug or limitation in
    **past tense** and the new behavior or fix in **present tense** so readers
    can immediately separate the broken prior behavior from the new contract
    (for substantial bugs or limitations, use two body paragraphs: the prior
    problem in past tense, then the fix in present tense; optional for routine
    doc or plan updates). Never describe both the old broken state and the new
    state in present tense. Active plans follow
    [planning workflow tense rules](workflows/planning.md#create-and-commit-the-active-plan)
    (present tense for baseline facts, future tense for planned work).
  - Keep artifact responsibilities separate so each artifact stays scannable
    for its audience without duplicating transient review output into permanent
    contracts: commit messages explain the problem, rationale, user-visible
    effect, and verification; code and comments explain mechanics; owning
    reference guides hold durable contracts; and review history and raw check
    output stay in reviews and validation output rather than commit bodies or
    permanent guides.

## Metaphors and imprecise words

A metaphor is allowed when it is the externally defined name of a concept that
a reader can look up outside this project (for example, `trust boundary` or
`handshake`). Removing an established name costs the reader the link to a
definition they can look up. Test: could it be the title of a section in a
reference book about the subject? Do not use a metaphor when it decorates a
concept that already has a plain name.

Replace a metaphor or vague word when any of these holds:

1. **A plain word has the same meaning:** Code is not `wired`; it is connected,
   invoked, enabled, or configured -- use the word that states what happens.
   You do not `hit` an endpoint; you send a request to it.
2. **The word rates the code instead of describing it:** A `sanity check` says
   how much the author trusts the check, not what it checks. Words like
   `quick`, `simple`, and `best` fail the same way (use concrete comparisons
   or state what the check does).
3. **The word is less exact than the thing it names:** `byte-level surgery` does
   not say which bytes change. A `generous` timeout does not say how long or
   what boundary it protects.
4. **The word is borrowed jargon when a common word means the same thing:** A
   `gloss` is a definition. A `corpus` is a set of files.

Standard software, Rust, networking, and cryptography terms (`timeout`,
`truncated`, `backoff`, `parse`, `response`, `omit`, `deadlock`, `idempotent`,
and similar established vocabulary) are always welcome and do not need glossary
approval; never replace an exact technical term with a vaguer everyday word
(such as replacing `truncated` with `cut` or `timeout` with `time limit`). Even
a defined term can still be wrong in context: use it only where its definition
holds, and check [Defined terms](#defined-terms) for house definitions and
preferred distinctions before replacing a word.

## Target writing style examples

- Avoid: "`wallet preview` compares pure validated assignments with one
  read-only public metadata snapshot, including while serving. It grants no
  authority and does not authenticate encrypted contents."
  Prefer: "`wallet preview` compares your config's wallet assignments against
  the wallet's public metadata without modifying state or unlocking encrypted
  keys, and works while serving."
- Avoid: "Configured policy applies on restart; rename itself grants no
  allocation or funding. With no managed profiles startup skips
  `configure_profiles`, preserving saved group enablement."
  Prefer: "`wallet rename` updates the group name on disk without allocating or
  funding wallets; the server picks up the new name on restart."
- Avoid: "Ordinary USDC payment selection treats balances/price hints as
  advisory; current payer ownership and explicit amount authority govern
  signing without triggering allocation/funding traversal."
  Prefer: "Payment selection uses cached balances and price hints as estimates,
  while payer ownership and the payment cap govern signing; insufficient funds
  never trigger wallet creation or funding."

## Defined terms

This glossary records project-specific terms and commonly confused security or
systems distinctions so financial, security, and operational claims stay
unambiguous. It is a house glossary, not a closed vocabulary list; standard
engineering terms outside this list remain valid without adding them here.

### Project and financial domain

- `Ironwood` -- the supported Zcash shielded pool in `x402_treazury`; Sapling,
  legacy Orchard, and transparent wallet receiving or shielding are rejected.
- `journal` -- the durable persisted record of accepted payment or funding
  inputs, signed bytes, original identities, and liabilities written before
  external disclosure.
- `funding claim` -- a managed wallet's one-time initial funding eligibility,
  consumed by its first positive USDC observation.
- `advisory balance` -- a cached balance or price hint used to rank or estimate
  payment selection, without authorizing top-ups or overriding chain truth.
- `reserve generation` -- a monotonic slot identifier tracking each
  reserve-slot transition (such as promotion, slot disablement, automatic
  release, or offline operator release) and separating a prior or displaced
  reserve claim from its replacement.
- `fail-closed`, `fail closed` -- reject or block an operation when required
  validation, policy, or transport isolation cannot complete, without falling
  back to a weaker transport or policy.

### Security

- `trust root` -- the root of a verification chain. Use it instead of
  `trust anchor`.
- `TOFU` -- Trust On First Use: an operator decision to pin an observed key,
  signer, or measurement without an existing trusted reference.
- `trust boundary` -- the line separating code, data, or network contexts with
  different privileges or verification guarantees.
- `attack surface` -- the set of entry points an attacker can reach.
- `defense in depth` -- a check of a different kind that still enforces
  security or safety when another check or component fails (for example,
  centralized public-destination egress checks backing up caller URL
  validation). Not `double enforcement` -- re-checking the same property in a
  second place or mirroring one limit with another (such as duplicating ZEC
  capital limits from USDC reserve targets), which drifts and duplicates
  ownership. Check each property in one place with clear ownership, then rely
  on it as an invariant downstream.
- `cache poisoning` -- writing an attacker-chosen value into a cache that other
  requests read.
- `security theater` -- a measure that gives the appearance of security without
  providing security. Use it only where the measure has no effect; describe a
  measure that helps an attacker directly.

### Systems and protocols

- `source of truth` -- the single authoritative location for a piece of data.
- `fast path`, `slow path` -- the branch taken when a cache or precondition is
  satisfied, and the branch taken when it is not.
- `happy path` -- the execution path where no error branch is taken.
- `thundering herd` -- many waiters proceeding at once when one shared result
  expires or becomes ready.
- `fan out` -- starting one unit of work per item concurrently.
- `thrashing` -- repeated eviction and refetch of the same cache entry.
- `sticky` sessions -- sending related requests to the same backend or session.
- `stale`, `fresh` -- in caching and derived-data contexts, outside or inside a
  validity window.
- `graceful shutdown`, `drain`, `in-flight` -- stop accepting new requests or
  connections, then finish work already started.
- `handshake` -- the TLS or protocol negotiation exchange.
- `magic bytes` -- the leading bytes that identify a file format.

### Adding a term

Add a term to this glossary only when it names a core `x402_treazury` concept
or resolves a recurring ambiguity or synonym choice across guides (such as
`trust root` instead of `trust anchor`, or `defense in depth` vs.
`double enforcement`). Do not add ordinary software or protocol vocabulary
whose standard meaning is already clear.
