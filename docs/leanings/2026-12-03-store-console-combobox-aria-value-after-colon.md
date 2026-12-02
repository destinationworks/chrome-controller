# 2026-12-03 — Chrome Web Store combobox ARIA value after colon

- **Status:** Resolved
- **Task/context:** Publishing Chrome Web Store release `1.3.3` via `npm run store:publish -- --listing --upload --submit` (`scripts/store-console.js`).
- **Unexpected observation or failure:** `--diff` reported `Category` and `Language` as differing even though the Developer Console already displayed `Developer Tools` and `English`, and `--listing` failed with `Console field "Category" did not keep the new value; nothing was saved`.
- **Evidence:** Inspecting the live Developer Console `combobox` locators showed Playwright's `ariaSnapshot()` now returns `- combobox "Category": Developer Tools` and `- combobox "Language": English` (`innerText: "Category\nCategory\nCategory\nDeveloper Tools"`), rather than embedding the value inside the quoted accessible name (`- combobox "Category* Developer Tools"`).
- **Approaches tried:**
  - **Attempt:** Re-running `--listing` after clearing the `--sign-in` profile lock.
    - **Outcome:** Did not work.
    - **Why:** `readControl()` in `scripts/store-console.js` only extracted text inside quotes (`"..."`) and stripped the field label, always returning `""` for modern combobox snapshots.
  - **Attempt:** Parsing both the quoted name suffix (`Category* Developer Tools`) and the post-colon ARIA snapshot value (`: Developer Tools`, including `[expanded]` attributes and YAML-quoted scalars).
    - **Outcome:** Worked.
    - **Why:** Both legacy and current Chrome Web Store Developer Console combobox snapshots resolve to the selected text without reading the label text duplicated in `innerText`.
- **Root cause:** `readControl()` assumed custom comboboxes always include their current value inside the quoted accessible name from `ariaSnapshot()`. Current Developer Console builds expose only the label in the quoted name and place the selected value after `: ` on the ARIA snapshot line.
- **Resolution:** Extracted `parseComboboxAriaValue(snapshot, label)` in `scripts/store-console.js` to read either the legacy post-label suffix inside the quoted name or the unquoted/YAML-quoted value after `:` on the first ARIA snapshot line.
- **Verification:** Added a regression test in `src/store-publish.test.ts` covering `- combobox "Category": Developer Tools`, `- combobox "Language" [expanded]: "English (United States)"`, and unselected/updated comboboxes, plus live `npm run store:publish -- --diff` confirmation.
- **Prevention/follow-up:** Keep regression coverage for both legacy quoted-name and post-colon ARIA combobox formats in `src/store-publish.test.ts`.
- **Reusable learning:** When reading custom `role="combobox"` controls via Playwright `ariaSnapshot()`, check both the accessible name suffix and the YAML value after `": "` (allowing `[...]` ARIA state attributes in between), never only the quoted name.
- **References:** `scripts/store-console.js`, `src/store-publish.test.ts`
