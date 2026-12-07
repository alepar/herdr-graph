# Creating a software-factory graph

This is a high-level guide to defining a graph instance for the organization described in [SOFTWARE-FACTORY-VISION.md](SOFTWARE-FACTORY-VISION.md). It distinguishes recommended factory conventions from current graph capabilities. [CURRENT-DESIGN.md](CURRENT-DESIGN.md) records the approved foundation contract; [GRAPH_STATE.md](GRAPH_STATE.md) describes its on-disk state.

Define team compositions, profession instructions, a factory rulebook, and project-specific bindings. Graph creates the identities and runtime bookkeeping when you instantiate them.

## Team compositions

Start with these compositions:

| Team template | Seats | Initial activation |
|---|---|---|
| Project team | Foreman, secretary, lead researcher | Foreman active; others dormant |
| Feature group | Designer, engineer, reviewer; researcher as needed | Activate according to the work |
| Investigation group | Lead investigator plus selected specialists | Lead active |
| Maintenance group | Steward; incident/reliability specialists as needed | Steward active when needed |
| System services | Summarizer | Activated for processing work; its own summaries disabled |

Office and academy can follow once several projects need shared coordination or knowledge. Feature and investigation groups are applications inside a project teamspace, rather than nested workspaces.

For each team template, define:

- Composition: stable member IDs, names, which seats are reused versus created, and initial activation. Record concrete reuse choices when instantiating the application.
- Communication: shared discussion threads and which members participate.
- Defaults: harness, model, launch arguments, and transcript-summary eligibility.
- Operating practice: purpose, coordination owner, escalation destination, staffing criteria, and conditions for retiring the group or handing off its commitments.

Operating practice belongs in instructions/rules. Current graph template relationships encode thread participation; foreman authority and escalation policy need explicit instructions.

## Reusable seat templates

Define reusable seat templates for professions such as researcher, designer and engineer. Team-template members reference these definitions and specialize them. There is no separate profession-role object layer. Sharing a definition creates independent seats on instantiation; sharing an actual seat requires explicit reuse.

For each reusable seat template, define instructions and runtime defaults:

| Profession | Essential instructions |
|---|---|
| Foreman | Own direction, assemble collaborators, route decisions, track commitments, identify acceptance/release owners |
| Secretary | Preserve decisions, triage incoming information, route messages, maintain discoverable handoffs |
| Lead researcher / investigator | Maintain evidence and uncertainty, investigate questions, publish supported conclusions |
| Designer | Explore intent with the human, record decisions and rationale, produce implementable designs |
| Engineer | Execute owned work, use isolated worktrees, verify behavior, deliver reviewable changes |
| Reviewer | Evaluate against intent and evidence, distinguish defects from preferences, report unresolved concerns |
| Steward | Maintain system knowledge, investigate incidents, own authorized monitoring and recovery |
| Summarizer | Dispatch processing, track successful coverage, scan leftovers, handle missing inputs |

Each instruction set should also specify authority boundaries, expected outputs, collaboration practices, context-loading instructions, and recovery/handoff behavior.

The reusable-seat-template model is implemented. Both kinds share `TemplateId` and the `templates/<name>/` namespace: `kind = "seat"` supplies reusable instructions/defaults; `kind = "team"` contains members/relationships and is the only kind accepted by application apply. Omitted kind reads as team for existing records. Each team member can use a typed `seat_template = "tpl_…"` reference and `responsibility` text; unknown references and references to team definitions are rejected. Template kind cannot change during an edit.

Operational markers use `system_duty` (`system`, `cron`, `dispatcher`, `summarizer`). Existing `role` fields and CLI `--role` remain read aliases; `--system-duty` is canonical. The unused profession `role_ref` is ignored. Designated summarizer discovery and source-summary eligibility retain their behavior.

## Instructions for an instantiated seat

Recommended instruction structure:

```text
Factory-wide rules
  + project rules and knowledge references
  + reusable seat-template instructions
  + this template member's responsibility
  + this instance's scope and bindings
  + explicit seat overrides
```

`herdr-graph seat --instructions` and the SessionStart hook render this committed instruction stack automatically (capped at 9000 bytes in the hook; `herdr-graph instructions stack <seat>` shows what is loaded vs stale). Project- and instance-specific details still live in the instruction files: which project/feature, who coordinates it, what is authorized, which threads to use, and where its work/evidence live. Keep task progress in Beads and knowledge in the project's existing knowledge system.

`/seat` exposes live references to reusable template records/instructions, every participating application's member specialization/responsibility, application records, the seat record/context and scoped rules. It does not interpolate project names or produce a semantic brief. New reusable members keep specialization in the template; legacy inline members retain initial member-AGENTS copying into seat context. Existing context files are preserved.

Use `herdr-graph plan template create|edit <name-or-id> --from <file.toml>` followed by the ordinary confirmation/apply flow. The create/edit document accepts root and member `agents_md` strings. Omission keeps an existing file; an empty string clears it. Instruction files outside templates (global and teamspace `rules/<name>.md`, seat `AGENTS.md` and `rules/<name>.md`) change through `herdr-graph plan instructions set|clear <global|teamspace|seat> [<target>] <file> [--from <path>]`, with the same confirmation/apply flow, a unified diff and undo; `herdr-graph instructions show` reads them. `content write` was removed (its stub exits 2); transcript summaries are stored with `herdr-graph request complete <rq> --summary-from <file> --covered <a-b>`.

Approved runtime precedence for reusable seat templates:

```text
seat instance override → team member override → seat template default
  → team template default → graph default
```

This order applies to harness, model, arguments and summary eligibility. Explicit empty arguments override inherited arguments. When an existing seat is explicitly reused, its canonical template reference controls runtime configuration; the additional application contributes instruction context and membership.

Applicable fields fall back to built-in defaults when none is configured. This runtime precedence is separate from the recommended instruction structure above. Live definition/reference changes and instruction edits appear in reviewed plans and apply immediately through reconciliation, including required session replacements for surviving reused seats. Explicit overrides remain in force. Undo restores prior configuration/instructions and detects conflicting later edits; native resume remains limited by the harness.

## Other state and materials

Beyond templates, define:

| State/material | Contents |
|---|---|
| Factory rules | Delegation, approval, acceptance/release, escalation, attribution, review effort and retirement policy |
| Project teamspace | Project name, repository association, project rules, knowledge/work-system references |
| Application bindings | Application name, selected template, member-to-seat mapping, reused seats, additions and exclusions |
| Threads | Automatically managed team/seat channels; explicit feature, investigation, announcements or intake discussions |
| Task recipes and skills | Investigation, feature delivery, defect repair, maintenance; expected evidence and handoff conditions |
| Recovery references | Monitoring jobs, cadence, authorization, last processed position and renewal practice |
| Instance defaults | Default harness/model and designated summarizer seat |

Some of these are graph records; others are instructions or references to external systems. Graph supplies organizational identity, template applications and participation intent. Beads owns project work, herdr-threads owns actual memberships/messages/receipts, and the chosen knowledge and scheduling systems own their respective records. Linking those materials does not move their ownership into graph.

You generally do not hand-author clone/session history, transcript indexes, processing requests, or undo/operation records. Graph produces those.

The shipped `project-team` and `feature-team` templates are starting examples: they contain foreman/researcher/engineer and engineer/reviewer respectively. Both teams reference the same reusable engineer definition and create independent seats. Engineer, researcher, reviewer and designer seat definitions are supplied.

### The `software-factory` template

`software-factory` is a starting composition for a project teamspace in the [software factory vision](SOFTWARE-FACTORY-VISION.md):

| Member | Startup | Seat template | Responsibility |
|---|---|---|---|
| foreman | active | — | Direction, organizing work, routing, project conflicts, outcomes |
| secretary | deferred | — | Incoming information, decisions and commitments, routing |
| lead-researcher | deferred | researcher | Project knowledge, uncertainty, evidence for decisions |
| designer | deferred | designer | The experience of changes, worked out with the user |
| engineer | deferred | engineer | Developing and verifying changes |

All members share a `project` thread. The template's `AGENTS.md` holds the factory rulebook, which renders for every member; each member's `AGENTS.md` describes its role and how its work concludes. For temporary feature capacity, apply `feature-team` in the same teamspace.

What it does not do, because graph has no mechanism for it: assign managers, enforce evidence or acceptance, enforce budgets or work-in-progress limits, run task recipes, or hold retirement until commitments have an owner. The rulebook describes these as practice. To make the foreman the teamspace's escalation point, apply `herdr-graph plan manager set <teamspace> foreman` after the application. Project-specific rules belong in teamspace `rules/<name>.md` (`plan instructions set teamspace`), not in the template.

New instances get the template from `init --with-examples`. An existing instance cannot rerun the install, so load the template with `herdr-graph plan template create software-factory --from <doc.toml>`. Build the document from `templates/software-factory/template.toml`: drop `schema`, `id`, `rev` and the member `id`s, then add the root `AGENTS.md` as `agents_md` and each `members/<name>/AGENTS.md` as that member's `agents_md`. Members reference the shipped `researcher`, `designer` and `engineer` seat templates by id. If your instance lacks those templates, point `seat_template` at your own.
