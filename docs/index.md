---
template: splash
hero:
  tagline: Choose which model runs on your computer and which apps can use it. Apps can transcribe a recording, translate a note or describe a photo without uploading it.
  image:
    html: |
      <figure class="flight-plate">
        <img src="./images/aileron/flight.svg" width="192" height="112" alt="The Aileron wing in flight">
        <figcaption>Apps request a task through the desktop portal.</figcaption>
      </figure>
  actions:
    - text: Build from source
      link: ./build-from-source/
    - text: Build an app
      link: ./app-developer-guide/
      variant: minimal
---
# Local models on the Linux desktop

Aileron proposes a [platform API for on-device inference](platform-api.md).
An app asks the desktop portal for a task such as `language.summarize`.
The user can change the model for summaries without reconfiguring the app.

<p class="prototype-note">This prototype needs Aileron's patched desktop portal. On Fedora Workstation 45 for x86_64, <a href="testing-preview.md">try the packaged demo</a> when a prerelease is available. To test without a model or a change to your desktop portal, <a href="../tests/portal/README.md">run the portal tests</a>.</p>

<div class="handbook">
  <section class="guide-index" aria-labelledby="guides">
    <h2 id="guides">Developer guides</h2>
    <dl>
      <dt><a href="app-developer-guide.md">App developer guide</a></dt>
      <dd>Request a task and stream the result into your app.</dd>
      <dt><a href="rust-client.md">Rust client</a></dt>
      <dd>Add <code>aileron-portal-client</code> to a Tokio app and stream a summary.</dd>
      <dt><a href="tool-calling.md">Tool calls and approval</a></dt>
      <dd>Decide which actions a model can request.</dd>
      <dt><a href="runtime-protocol.md">Connect an inference engine</a></dt>
      <dd>Write the program that runs inside a model's container and answers the daemon's requests.</dd>
      <dt><a href="distro-packaging.md">Distribution packaging</a></dt>
      <dd>Ship the service, runtimes and model catalog.</dd>
    </dl>
    <a class="demo-link" href="development.md#run-the-demo"><img src="images/aileron/demo.svg" alt="" width="34" height="34">Open Aileron Demo</a>
  </section>
  <section class="field-feature" aria-labelledby="field-notes">
    <h2 id="field-notes">Blog</h2>
    <img class="feature-photo" src="images/walkman-open.webp" alt="A circuit board lifted out of a cassette player" width="1400" height="1050">
    <p class="feature-credit">Walkman teardown by <a href="https://commons.wikimedia.org/wiki/File:Original_1979_Sony_TPS-L2_Walkman_Teardown_(18639086286).jpg">Dave Jones</a>, <a href="https://creativecommons.org/licenses/by/2.0/">CC BY 2.0</a>. Cropped.</p>
    <h3><a href="field-notes.md">The laptop on the folding table</a></h3>
    <p>Where does the washer go? At a repair café, Lena uses a Linux laptop to make the owner a diagram with instructions in German and English.</p>
    <nav class="study-links" aria-label="Scenes from the repair café">
      <a href="field-notes.md#dictation"><img src="images/aileron/audio-study.svg" alt="">Dictate the note</a>
      <a href="field-notes.md#bench"><img src="images/aileron/image-study.svg" alt="">Mark the photo</a>
      <a href="field-notes.md#loan"><img src="images/aileron/text-study.svg" alt="">Find the fix</a>
    </nav>
  </section>
</div>
