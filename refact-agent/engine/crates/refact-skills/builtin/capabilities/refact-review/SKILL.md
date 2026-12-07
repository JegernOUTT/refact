---
name: refact-review
description: Run evidence-based code review and adversarial validation; use the Review Canvas when the chat has one.
user-invocable: false
---

# Code review and adversarial verification

## Pin scope before inspection

- Match the requested diff, branch, commit range, or current changes. If the user asks only for review, do not edit the candidate or publish comments. Inspect both the diff and surrounding code and callers at the right revision. Record the base, candidate, checkout, and acceptance criteria independently of branch names that can move.
- In a Review Chat, start with `review_read` to recover the target, changed files, policy, and existing findings. Keep Canvas actions scoped to that target. Use `review_finding` to record anchored findings, `review_reply` for discussions, and `review_source` or `review_tour` where navigation or a walkthrough is useful. Ordinary chats can review a pinned diff without a Canvas. Use `builtin:capability:refact-codegraph-review` for change-neighborhood and index caveats.

## Find and challenge issues

- Choose relevant domains: changed acceptance/rejection boundaries, integration and serialization, security and privacy, concurrency and lifecycle, spec compliance, verification integrity and missing tests, concrete duplication cost, and avoidable resource use. A missing test is valuable to report when a plausible wrong implementation would still pass.
- For significant changes, PR or merge finalization, and requested code-quality or bug review, use independent subagents with different permitted concrete `model_name` values against the same pinned candidate. Assign explicit domains; restrict tools to evidence reads unless authorized verification is needed. Ask for location, trigger, violated contract, impact, and counterevidence. If delegation is unavailable, review directly and state that limitation.
- After independent discovery, exchange findings while reviewers are running or send them to fresh challengers. Require one adversarial round that attempts refutation from source or authorized reproduction; adjudicate on evidence, not model majority. Re-review affected findings after changing the candidate. Preserve unresolved disagreement and report unchecked domains.

## Report and preserve evidence

- Prioritize actionable findings and cite exact lines in the correct revision. Separate reproduced behavior from source-backed predictions and suggestions. For maintainability, name the concrete future cost; style preferences are optional. Do not infer authorship or report unrelated pre-existing noise as a regression.
- Run tests only through authorized execution, and record the command and outcome. In a Review Chat, use `review_prepare_execution` to check execution readiness and `review_record_evidence` to attach an authorized process result when applicable. A finding shown in the Canvas or staged outbox is not a published remote comment. For a substantial Agent review, submit the standalone goal completion report even when there are no findings.

- `review_open` is native; it pins a comparison or stack in an isolated review checkout. Use `review_read` with the intended member/side for captured lines. Delegated workers report back to the owning Review Chat; they do not author Canvas findings themselves.
- For execution evidence, prepare the retained material, run an authorized process in the review checkout, then record its terminal process ID and prepared material ID. The tool retains observed output, not proof the run corresponds to every input of the original comparison. Describe the run in the finding or cite it on a tour; finding evidence IDs must be applicable sources. `review_outbox(send=true)` publishes remotely; only do so when authorized.
