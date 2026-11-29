## Backwards compatibility

When a change could break something that still holds or expects the old
form, ask the user before writing any code whether to keep backwards
compatibility, and wait for the answer. That means anything outside the
change itself: users' copies of provision scripts and plugins, built images
and VM metadata on disk, config files, older Rex versions in existing images,
or scripts that call sendit's CLI. If every producer and consumer of the old
form changes in the same edit, there is nothing to ask about.

Name the old form and who may still have it, and offer:

- **Keep it:** handle the old form alongside the new one, e.g. with an extra
  branch for the older input or state.
- **Drop it:** support only the new form, and note it as **Breaking:** in
  CHANGELOG.md if users are affected.

If the concern only shows up during implementation, stop and ask then.
Never add compatibility code without asking.
