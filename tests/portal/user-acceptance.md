# Desktop acceptance test

Use the management app (`aileron`) and a sandboxed Aileron Demo in the same
graphical login. Record the demo branch, assigned profile, and pass/fail for
each task. Use test inputs rather than personal documents.

1. **Find a model.** In Aileron, find the profile assigned to
   `language.summarize`. If none is assigned, install a compatible profile
   and assign it. Note whether you can tell when it is ready.
2. **Get a summary.** In the demo, open **Text** and replace the sample passage with:
   “On Friday the town library opened a reading room with twelve seats.
   Volunteers donated the furniture.” Select **Summarize**. On a fresh
   permission record, allow the request. Expect a summary that preserves
   the library and seat count, followed by **Summary complete**.
3. **Repeat and cancel.** Start another summary and select **Cancel**
   while it is running. Check that the output stops and that you can
   summarize again without relaunching the app or granting access again.
4. **Change consent.** Reopen the manager to load the fresh permission.
   In Aileron's **App Permissions**, deny text generation
   for `io.github.razzeee.aileron.Demo`. Start a new summary. Expect denial
   and no generated text. Allow text generation again and check that a new
   request succeeds.
5. **Try vision and speech.** With compatible assigned profiles, use **Image**
   to describe a test image with a recognizable object. In **Audio**,
   record “the library opens on Friday” and transcribe it. Check the actual
   object and words, and record any prompt or failure separately for each.

6. **Recover task readiness.** In a disposable test login, stop the Aileron
   daemon and open **Task Assignments**. Expect an error with **Retry**.
   Start the daemon and select **Retry**. The task rows should return without
   restarting the manager.
7. **Remove a fallback.** Use a disposable store with a preferred user image
   and an idle fallback for the same profile. No installed profile should
   use that fallback as its preferred image. Run **Remove unused** and verify
   both remain. Select **Remove** on the fallback and cancel: both should
   still be present. Repeat and confirm: only the fallback should disappear.
   Run a request with the profile to verify the preferred runtime still works.

For a human session, let the participant drive. Record where they needed help,
the visible result or error, and which tasks were skipped. Automated portal
tests and a successful UI smoke test do not establish that a participant
could complete these tasks unaided.
