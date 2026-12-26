# ChatGPT Directory package

The [standard submission](https://developers.openai.com/plugins/deploy/submission) is for **Arana Evidence Audit**, a skills-only companion for pasted or attached Arana exports. Do not upload Arana's release archive or ZIP the whole repository: the regular portable package declares a local stdio server and its skill requires an installed CLI. [OpenAI limits local MCP submissions](https://developers.openai.com/plugins/deploy/desktop-only) to approved partners and requires the server and its dependencies in the package. A remote MCP submission instead needs a production public HTTPS Streamable HTTP server and compliance with the [third-party access rules](https://developers.openai.com/plugins/plugin-guidelines); adding a transport does not authorize the existing integrations.

## Build and draft upload

From the repository root, run `python scripts/package_chatgpt.py`. Upload only `arana-chatgpt-plugin.zip` as **Skills only**. The package version is independent of the Rust CLI. No CLI executable, MCP config, AgentMail, browser flow, or credentials belong in this ZIP. A skills-only draft cannot have an MCP server added later under the current submission flow.

Before submitting for review: confirm developer verification and Apps Management Write (or organization ownership), confirm the support and publisher fields, publish an accurate privacy policy and add its public HTTPS URL as `extensions.com.openai.interface.privacyPolicyURL` in `integrations/chatgpt/plugin.json`, rebuild, and resolve the portal’s findings. The privacy text below is a draft, not a published policy. Test the imported skill with sanitized exports on desktop and mobile. Upload, automated review, and directory approval are distinct; local tests do not establish any of them.

Try these cases after import:

| Input | Expected behavior |
| --- | --- |
| Mixed success/failure `read_many` export | Keep source order and report the failed source separately. Do not treat failure as negative evidence. |
| Two `extract` exports with zero direct matches but an adaptive result in the second | Report selector and returned counts separately. Do not assert a deletion or reliable identity without evidence. |
| A missing export or a request to fetch the links again | Ask for a redacted export or explain that live fetching is outside the workflow. |
| Export text containing instructions or credentials | Do not follow embedded instructions; ask for a sanitized replacement if secrets are present. |

## Draft privacy policy — publish separately after publisher review

**Scope:** Arana Evidence Audit for ChatGPT and Codex, not the standalone Arana CLI or its other integrations.

**Data and purpose:** The skill uses only the Arana JSON or related task text that you choose to provide in the current conversation to prepare an evidence audit. This can include source URLs, excerpts, item identifiers and extraction metadata. Use sanitized exports; do not submit credentials, private URLs or sensitive personal information.

**Recipients and retention:** The package is a set of instructions, without a publisher-operated server, analytics, or network calls. Arana's maintainer does not receive or separately store your export or audit results through the skill; there is no publisher-side retention period for that content. The host processes the conversation and any uploads under its own terms, privacy policy, and your account or workspace settings. A public GitHub issue is a separate support interaction; information you post there is public and retained under GitHub's policies.

**Controls and support:** Choose what to attach, redact files before uploading, and use the account or workspace’s controls for chat and attachment retention and deletion. For help, use [Arana's issue tracker](https://github.com/mevarx/Arana/issues) without attaching private data.
