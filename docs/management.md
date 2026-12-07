# Management interface

## Report search

The report list updates in place when the search field loses focus or Enter is pressed. Qualifier names and
low-cardinality values are suggested at the caret. Fifty reports are loaded at a time, and **Show more…** appends the
next page without navigating away. Plain words search report identifiers, types, client versions, build descriptions,
and all submitted field values. Qualifiers restrict a value to one property:

```text
platform:linux kind:crash
version:"Ladybird Nightly" architecture:arm64
state:triage state:confirmed signal:sigabrt
```

Built-in qualifiers are `state`, `kind`, `version`, `client_version`, `build`, `id` and `report`. State values are
`triage`, `confirmed`, `resolved` and `rejected`. Repeating a qualifier matches any of its values, so
`state:triage state:confirmed` includes both states. Different qualifiers are combined, so adding `platform:linux`
restricts both states to Linux reports. The default is `state:triage state:confirmed`. Any other qualifier is treated as
a submitted field key. Values containing spaces can be quoted.

Report metadata and single-line diagnostic fields provide filter buttons that construct the corresponding qualified
search.

Stack trace fields render as a frame table with the exact original text available below it. Reports stores that text
unchanged. A report is signed when it is accepted, and a background job signs existing reports and regenerates old
signatures when the algorithm version changes. A new report whose signature exactly matches one active issue is linked
to it automatically; other possible matches appear on unassigned report pages for maintainers to review and link
manually. Signature data is removed when its report is purged.

The report list folds reports with the same stack signature into one row, with the number of reports it holds. The row
is placed where the most recent of them is, and opens to show them. Groups are made in the browser from the reports that
are loaded, so a group grows as more reports are loaded, and nothing is stored.

A source that sends the same report again, such as a browser caught in a crash loop, does not add another report. The
report it sent first counts how often it was received, which the list shows, and its activity lists each repeat as
`report.resubmitted`. A repeat's submission is still given an ID of its own. Opening that ID as a report opens the
report it repeats, which says so, and opening an issue's ID as a report opens the issue. Any other ID that names no
report, in the version 7 UUID form that report IDs take, gets a page that says so.

A report that is linked to an issue is confirmed while the issue is open and resolved when the issue is. Resolving or
reopening an issue, on GitHub or here, moves its reports along, and the audit log records those changes without an
actor. Resolved reports are not in the default list; `state:resolved` finds them.

A resolved issue takes no reports automatically, unless its **Fixed in** box names the first release with the fix, from
the releases listed in Settings. Every release published after it is taken to have the fix too. Saving a release links
the crash reports in triage with the issue's signature that come from releases published before it, which resolves them.
Later reports from those releases are linked as they arrive. Reports from the named release or later, which may be
regressions, stay in triage: The issue page lists them under **Possible regressions**, and their own pages suggest the
issue with a **Possible regression** badge. Reports from versions that aren't listed are never linked this way, until
their release is added. Clearing the box links nothing, and a report that was unlinked from an issue isn't linked this
way again. If an open issue's reports share the signature, that issue takes new reports as they arrive, and saving
leaves the reports already in triage where they are. A report also stays in triage when its signature is shared by two
open issues, or, with no open issue, by two resolved issues that name their fix release; a resolved issue without one
doesn't count.

A possible regression isn't linked to its resolved issue, which would resolve it. **Reopen as regression…** asks first,
then reopens the GitHub issue as you, with a public comment that you can change or leave empty, clears **Fixed in**, and
links the report, which the reopened issue confirms. Other reports of the issue are confirmed again too, as when it's
reopened on GitHub. A possible regression that is a different crash with the same signature can get an issue of its own.

Report actions can confirm a report, return an unlinked report to triage, or reject a report with a confirmation dialog.
The dialog takes an optional reason of up to 500 characters, which the audit log records with the rejection and the
report’s activity list shows in full. Rejected reports remain available through `state:rejected`; retention still
governs when their data is removed. Adding a report to an issue confirms it.

A report that isn’t linked to an issue can instead be resolved by the fix that resolved it: **Mark as resolved…** opens
a search for merged pull requests, and commits on the repository’s default branch, by words from their titles, a pull
request number, or a commit hash. Choosing one resolves the report with that fix: Its page shows the fix, and the audit
log records it. The report keeps the fix while it stays resolved and unlinked, and **Reopen report** returns it to
triage. A linked report is resolved only with its issue.

The report list can change several reports at once. Each row has a checkbox, the header of a folded group has one for
the reports of its group, and the table header has one for every report that is loaded. **Show more…** keeps the
selection, and a new search clears it. With reports selected, a bar above the list offers **Add to issue…**, **Mark as
resolved…**, **Confirm**, **Back to triage** and **Reject**, which change each report as its own page would: Adding them
to an issue links and confirms them, and marking them as resolved with a fix resolves them, as the issue workflow of one
report does. **Confirm** restores rejected reports that are linked to an issue, **Back to triage** unlinks linked
reports and returns rejected and resolved ones that aren’t linked to triage, and **Reject** rejects them. **Back to
triage** and **Reject** ask first, and **Reject** takes an optional reason for every report it rejects, as the dialog of
one report does. An action changes all of the selected reports or none of them: If one of them can’t make the change — a
report on another issue, an unlinked one to confirm, or a linked one to resolve with a fix — nothing changes, and the
bar says why. Reports already where the action leads are left alone. One action takes at most 200 reports, and each
report it changes gets the same audit events as a change from its page.

Blocking a submission source needs the report's stored identifier, which is cleared after the submission source
retention period (48 hours by default); the block action is then not shown. An active block keeps its own identifier
until it is lifted. Blocking rejects its future public API requests and rejects the selected report. The confirmation
also offers to reject other reports from that source that are still in triage.

The issue workflow opens from a report. Its combined search shows active issues already tracked in the service and
matching issues from the configured GitHub repository. A GitHub issue already tracked in the service appears only once.
Selecting an untracked GitHub issue creates the corresponding issue record and adds the report. Creating an issue
publishes it to GitHub and records it in the service as one operation. The editable draft uses the report type, selected
environment fields, the page URL, and the raw stack trace in a code block. It omits unknown fields and attachments,
except that a report with a screenshot gets a `{screenshot}` placeholder. When the issue is created, the screenshot is
uploaded to GitHub, through the same endpoint as dragging an image into an issue, with the upload account's token
(see [Screenshot uploads](deployment.md#screenshot-uploads)), and replaces the placeholder. If the upload fails, no
issue is created; remove the placeholder to continue without the screenshot. GitHub does not document this endpoint,
so it may stop working.
Maintainers can review and edit the public draft before creating it.
Images that were uploaded to GitHub, such as that screenshot, are shown in a tracked issue's description through
`/github-assets/<id>`: the service fetches the image from GitHub for the signed-in maintainer. GitHub redirects such
an image to storage whose address it chooses, which the content security policy cannot name. Only PNG, JPEG, GIF and
WebP images up to 10 MiB are served, and only from the fixed GitHub address. Every issue in the service has a GitHub issue at
creation. The issue list uses the same search interaction as the report list: Enter or leaving the field updates results
without reloading the page. Its default query is `state:unresolved state:needs_attention`; clearing the query shows all
states. Plain words search titles, issue IDs, and GitHub issue numbers. Use `state:resolved`, `state:rejected`,
`github:4812`, or an `id:` prefix to narrow results. Repeating `state:` includes either state, and GitHub-number search
also recognizes previous links kept as aliases.

GitHub controls the issue's title, description, and open or closed state. Signed GitHub webhooks update those cached
values in Reports. Report assignments remain intact when an issue is closed, deleted, or transferred. A deleted or moved
link is flagged for repair, and its previous GitHub identity stays associated with the issue. The report view links to
its tracked issue. From the issue view, a maintainer can unlink individual reports. Deleting an issue hides its Reports
record and unlinks all remaining reports without changing their state. Neither action changes the GitHub issue, and a
hidden issue cannot receive reports. Merging two tracked issues moves the reports to the destination. Maintainers update
the source GitHub issue separately. When `github.reports_issue_field_id` is configured, opening a tracked issue also
ensures its organization-only GitHub sidebar field links back to Reports. The field is set for newly created and
existing tracked issues.

## Reports as JSON

`GET /api/reports` returns the reports a search finds as JSON, for scripts. It takes the parameters of the report list:
`q` in the search syntax above, `issue`, and `since` and `until` as dates. Leaving `q` out applies the list's default;
a `q` without a `state:` qualifier, even an empty one, matches every state. A page holds fifty reports, newest first,
and `next` is the address of the next page, or `null` after the last one. Each report has its `id`, `kind`, `title`,
`state`, `version`, `build`, `received_at`, `times_received`, stack `signature` and `issue_id`, and its submitted
`fields` by key, with stack traces in full. Like the pages, it needs a signed-in session.

`after`, a time in the form of `received_at`, keeps only the reports received after it. A report is only listed once the
admin service has checked whether its source sent it before. That is usually soon after its files are stored, but waits
while the admin service is down or behind, so a script that watches for new reports should ask from as long before the
newest one it has seen as it can afford, and skip the IDs it already has. A report held up for longer than that is
missed.

## A report as JSON

`GET /api/reports/<id>` returns what a report's page shows as one JSON document, for scripts. It has the report's `id`,
`kind`, `title`, `state`, `version`, `build`, `received_at`, `times_received` and `fix`; its `issue`, or the
`suggested_issues` that share its stack signature while it has none; its submitted `fields` by key; `stacks`, which
gives each stack trace field's signature and its frames, each with a symbol, module, build ID and address; its
`attachments` with their addresses; and its activity as `events`. Like the pages, it needs a signed-in session.

## Signatures new in a version

`GET /api/signatures/new?version=<version>` returns, as JSON, the stack signatures first seen in a version: those whose
earliest report that wasn't rejected came from it, the most reported first. Each has its `signature`, the `title` and
`example_report_id` of its newest report, its number of `reports`, `reports_per_version`, `first_seen` and `last_seen`,
the `issue_ids` its reports are linked to, and `approximate_machines`. Reports with the same system fields, such as
processors, memory, GPU and distribution, count as one machine, and a report without its processors and memory counts
as one of its own. Like the pages, it needs a signed-in session.

## Runtime settings

A maintainer can share a report with an agent through **Share YAML** on the report page. One click creates a link,
`/share/<token>` on the admin address, and shows it in a dialog with a copy button. It is shown only then, and works for
24 hours without signing in. The link opens the report as YAML: the report's kind, state, build and submission time,
every field under its own name, the address of each attachment, and the tracked GitHub issue when there is one. The
text of the report comes from an anonymous reporter, and the document says so. The attachments are served under the same
link. A link cannot be revoked; it ends after 24 hours or with its report. Creating a link is in the audit log. Requests
for links are limited to 300 per minute in all, and the token is masked in the request logs.

Runtime configuration is stored as one active JSON document. Saving replaces that document after validating it against
compiled safety limits. The setting details panel describes the setting on the editor line containing the caret.

The `discord` object controls report notifications. Crash reports and web compatibility reports are announced in
separate channels: set `webhook_urls.crash` and `webhook_urls.web_compat` to the incoming-webhook URLs of those channels
to enable delivery. A kind of report whose webhook is `null` is not announced; its notifications wait in the queue until
the webhook is set, so delivery can be paused without discarding anything. The remaining values control queue polling,
request timeouts, retry delays, and the native-stack excerpt included in each message.

The `github` object holds everything about how the service uses GitHub: `repository` (the repository its issues link
to), `authorization_team` (who may sign in; changing it signs out every session), `reports_issue_field_id`,
`token_refresh_before_seconds` and `membership_recheck_seconds`. `labels.crash` and `labels.web_compat` list the labels
put on a GitHub issue created from a report of that kind, by default `crash` and `web compatibility`. Each is a list of
zero or more names, and GitHub only applies them when the maintainer who creates the issue has push access.

The `audit` object controls the audit log. `denied_sign_in_window_seconds` (default 600) limits how often one denied
GitHub account is recorded; 0 records every denial. `retention_days` (default 3650; 30 to 36500) is how long events are
kept, including those of purged reports.

`trusted_proxies` lists the proxies whose forwarding headers identify the original client address. Each entry is a CIDR
range or a DNS name. The public API resolves names itself and trusts only the addresses it received, never the name. It
uses a resolution for at most five minutes, so a proxy that gets a new address is trusted at that address within that
time. If a name cannot be resolved again, the previous addresses stay in use and a warning is logged. The public API
refuses to start when a name does not resolve at all. Deploy a release that understands names before saving one, because
an older public API cannot read the configuration afterwards.

Recognized field definitions control labels, value types, and display order. Drag a row handle to reorder it; the new
order is saved immediately. Unknown fields remain available in reports until a definition is added.

**Releases** lists the Ladybird releases and when each was published, in UTC. Add a release when it is published, with
its version exactly as the release's reports send it. A release's time can be changed, and a release can be removed
unless an issue's **Fixed in** names it. A rejected or merged issue doesn't count, and removing the release clears its
**Fixed in**. Adding a release, or changing its time, links its reports in triage that this places before an issue's
fix. Changing the time of a release that **Fixed in** names links the issue's reports as saving **Fixed in** does.
Links aren't undone: When a corrected time, or an earlier **Fixed in**, places a linked report's release at or after the
fix, unlink the report to return it to triage as a possible regression.

## Audit log

The audit log records report submissions, sign-ins and sign-outs, configuration changes, field definition changes,
release list changes, source blocks, and issue actions. Action names describe the operation; details record the
affected fields or state transition. For example, `report.update_state` includes `from` and `to` values. Configuration
events record changed setting paths without storing their values again. Anonymous report submission events have no
maintainer actor.

`session.denied` records a GitHub account that completed sign-in but is not on the authorization team. Its login is
shown in the actor column and its GitHub ID is in the details. Repeated denials are limited by
`audit.denied_sign_in_window_seconds` (see Runtime settings). GitHub outages and rate limits during sign-in are not
recorded as denials.
