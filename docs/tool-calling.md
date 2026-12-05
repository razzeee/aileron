# Tool calls and approval

The model can ask your app to run a tool. Your app decides whether to run it.
The portal checks the app's permission to use the model. That permission does
not authorize a calendar lookup, file change or other tool action.

## Who reads the calendar?

<figure class="tool-branches">
  <div class="tool-proposal"><strong>The model proposes a lookup.</strong> “Am I free on Friday?” The model returns a tool name and a date. It has not read the calendar.</div>
  <div class="tool-decision">The app validates the call and asks to read Friday's events.</div>
  <div class="tool-outcomes">
    <div><strong>User allows it</strong> The app reads the calendar and returns the lookup result.</div>
    <div><strong>User declines</strong> The app reports the refusal. No calendar data leaves the app.</div>
  </div>
  <figcaption>Both paths return a result for the same tool call. Only one runs the lookup.</figcaption>
</figure>

## Handle a tool call

1. Pass tool definitions to `StreamRespondGuided`. Give each tool a `name`,
   `description` and `schema_json`. Serialize the JSON Schema for its arguments
   as a string. For example, a calendar lookup can require a `date` string.
2. When the portal returns a `ToolCall`, look up its name in your app's tool
   registry. Parse `arguments_json` and validate it against the registered
   schema. Reject unknown names, invalid arguments and actions the app does
   not permit.
3. Before reading sensitive data, writing files, running commands, using the
   network or affecting another app, ask the user to approve the action. Show
   what the tool will read or change. The demo's dialog shows the tool name,
   the proposed arguments and the effect of running it.
4. Run the approved action in your app. Return a `ToolResult` with the
   matching call ID through `StreamSubmitToolResultsGuided`. If the user
   declines or the action fails, report that outcome in the result. Submit
   the same guided fields or response schema used for the initial request.
