# The laptop on the folding table

<div class="cover">
  <div class="cover-copy">
  <p>A repair café volunteer makes a bilingual note to tuck inside a cassette player's case.</p></div>
  <img src="images/walkman-open.webp" width="1400" height="1050" alt="A hand lifts a Walkman's circuit board, exposing the gears and belt underneath.">
</div>
<p class="credit">Inside a 1979 Sony Walkman TPS-L2. <a href="https://commons.wikimedia.org/wiki/File:Original_1979_Sony_TPS-L2_Walkman_Teardown_(18639086286).jpg">Photo by Dave Jones</a>, <a href="https://creativecommons.org/licenses/by/2.0/">CC BY 2.0</a>. Resized and cropped to fit.</p>

<p class="deck">At Saturday's repair café, a visitor brings Lena a cassette player that won't play at a steady speed. Inside, the belt runs over a wobbly wheel called a pulley. A thin metal washer has slipped out from underneath it. The visitor asks, "Can I take a picture so I remember where it goes?"</p>

They decide to print a diagram with one sentence about the washer. The notes app and photo editor can share models on the café's Linux laptop, but each needs permission for its task. Lena lets the notes app transcribe her voice and the editor select a part in the picture. The recording and photo stay on the laptop.

<p class="note">The café and its apps are fictional. To try Aileron on Fedora, see the <a href="testing-preview.md">demo setup guide</a>. The prototype needs a patched desktop portal. On the laptop, you choose which installed model profile handles each task.</p>
<figure>
  <img src="images/repair-lab.webp" width="1100" height="734" alt="A repairer holds a phone open with one hand and works a screwdriver with the other. A laptop sits beside the work mat.">
  <figcaption>A phone repair at Hamburg's Repair Lab in 2019.
    <a href="https://commons.wikimedia.org/wiki/File:Repair_Lab_(48115787881).jpg">Photo by Alena Zielinski for Redaktion NdW</a>,
    <a href="https://creativecommons.org/licenses/by/2.0/">CC BY 2.0</a>. Resized for this page.</figcaption>
</figure>

## Write down the instruction {#dictation}

Lena holds up the pulley while the visitor presses the microphone button on the laptop. She dictates the instruction in German. The visitor asks for it in English, and they check the translation together.

They keep the text and discard the microphone audio. The laptop can still read the instruction aloud later using a synthetic voice.

## Show where the washer goes {#bench}

The visitor puts the washer back. Lena lowers the pulley onto it, and the visitor takes a photo. When Lena clicks the pulley, the editor asks the model to outline it. The washer is hidden now, so Lena draws it in herself.

<figure>
  <div class="pulley-photo">
    <img src="images/walkman-drive.webp" width="1400" height="1050" loading="lazy" alt="A mint outline marks the large white pulley on the right, where the black belt turns back toward the circuit board.">
    <svg viewBox="0 0 700 525" aria-hidden="true">
      <ellipse cx="484" cy="287" rx="50" ry="43" fill="#42ead4" fill-opacity=".29" stroke="#123933" stroke-width="5"/>
      <ellipse cx="484" cy="287" rx="50" ry="43" fill="none" stroke="#91fff0" stroke-width="2.5"/>
      <path d="M524 315l55 61h31" fill="none" stroke="#91fff0" stroke-width="3"/>
      <rect x="528" y="373" width="144" height="35" rx="4" fill="#123933"/>
      <text x="600" y="396" fill="white" font-size="17" text-anchor="middle">Selected pulley</text>
    </svg>
  </div>
  <figcaption>The selection follows the pulley, not the toothed gear beneath it. <a href="https://commons.wikimedia.org/wiki/File:Original_1979_Sony_TPS-L2_Walkman_Teardown_(18660679842).jpg">Photo by Dave Jones</a>, <a href="https://creativecommons.org/licenses/by/2.0/">CC BY 2.0</a>. Resized and annotated.</figcaption>
</figure>

Under her drawing, Lena prints the instruction in both languages:

> <span lang="de">Setz die Unterlegscheibe wieder unter die Riemenscheibe.</span>
>
> Put the washer back under the pulley.

## Read a label in a photo {#read-region}

There is a paper label to the left of the drive belt. The visitor wants to copy its code into the repair note. They can't select the letters as text in the photo.

<figure class="label-detail">
  <img src="images/walkman-label.webp" width="327" height="121" loading="lazy" alt="A cream paper label on the metal chassis reads S00501L.">
  <figcaption>The same chassis label, cropped and rotated for reading. <a href="https://commons.wikimedia.org/wiki/File:Original_1979_Sony_TPS-L2_Walkman_Teardown_(18660679842).jpg">Photo by Dave Jones</a>, <a href="https://creativecommons.org/licenses/by/2.0/">CC BY 2.0</a>.</figcaption>
</figure>

The visitor draws a box around the label with a desktop shortcut. The desktop gives the accessibility app access to that patch of screen. The app asks Aileron to recognize the text and read it aloud. The visitor checks the last character against the photo: it's an L. The same shortcut works on a scanned service manual. Permission to recognize text doesn't give the app permission to capture the screen.

## Find the fix without knowing the part's name {#loan}

Lena saves a copy in the café's repairs folder under "wobbly pulley". Months later, a volunteer working on another player searches for "belt wheel shakes". The file manager compares the meaning of the search with the saved notes, and the volunteer finds Lena's diagram.

## What else could the café make?

<details><summary>A parts diagram you can read by touch</summary>
<p>Use the estimated depth in a bench photo to separate foreground parts. A volunteer cleans up the outlines, adds tactile labels and prints the sheet on paper that swells along the printed lines. A visitor can feel where the loose parts sit before reaching for them.</p></details>
<details><summary>Play a workbench photo with the laptop keyboard</summary>
<p>For a children's workshop, a volunteer opens a photo of the workbench on the café laptop. She clicks the washer, and the app selects its outline. She assigns it a bell sound and the <kbd>W</kbd> key. She gives the pulley a drum sound and the <kbd>P</kbd> key. A child presses W, W, P: the washer lights up for each ring, then the pulley lights up on the drumbeat.</p></details>
<details><summary>Let another café reuse the note layout</summary>
<p>Lena shares a blank template with a nearby café. Under the space for a picture, it asks, "What should the owner remember when putting this back together?" A volunteer dictates an answer. The café's own model drafts one sentence for the volunteer to check before printing. The template contains no visitor photos or recordings.</p></details>

## API field guide {#index}

A sandboxed app with version-1 entitlements declares which experimental portal interfaces it needs. The user still decides whether the app can use them. The app opens a session for each task. The user can assign one profile to several tasks it supports.

<details open><summary>Editing and indexing repair notes with Language</summary>
<dl>
<dt><code>language.summarize</code></dt><dd>Turn Lena's bench notes into a short account of the fix for the owner to take home.</dd>
<dt><code>language.translate</code></dt><dd>Translate the approved note into Polish. Keep the original beside it.</dd>
<dt><code>language.rephrase</code></dt><dd>Rewrite each instruction as a single sentence for a large-print edition.</dd>
<dt><code>language.classify</code> / StreamClassify</dt><dd>On Language1 version 2 or later, give the classifier a choice of labels: symptom, parts list or fix. Let volunteers move a misplaced note.</dd>
<dt><code>language.extract</code></dt><dd>Copy the part name and device model into separate fields. Flag missing details for review.</dd>
<dt><code>language.analyze</code></dt><dd>Compare two conflicting repair notes. List the disputed steps and questions for Lena.</dd>
<dt><code>language.embed</code></dt><dd>Find a repair by its symptom. Store the embedding pipeline ID with the indexed note and rebuild the index if the model changes to an incompatible pipeline.</dd>
</dl>

<p>Use <code>StreamResponse</code> for prose. Use <code>StreamRespondGuided</code> for schema-checked fields or a proposed tool call. If a reader asks "Is there a spare?", the app checks the arguments before it looks in the inventory. It can also refuse the lookup. It passes the outcome back with <code>StreamSubmitToolResultsGuided</code>. For file search, <code>StreamEmbed</code> returns the numbers the file manager compares against its index.</p>

</details>
<details><summary>Recording and reading aloud with SpokenLanguage</summary>
<dl>
<dt><code>speech.transcribe</code> / StreamTranscribe</dt><dd>Write down Lena's German instruction in German using audio from the laptop microphone.</dd>
<dt><code>speech.translate</code> / StreamTranscribe</dt><dd>Translate the same German recording into English text for the visitor.</dd>
<dt>StreamTranscribeClips</dt><dd>On SpokenLanguage1 version 2 or later, send up to eight separate recordings in one request. Use the clip index to attach each result to the right repair note.</dd>
<dt><code>speech.synthesize</code> / StreamSynthesize</dt><dd>Read the approved instruction aloud. The app can play or save each chunk of audio as it arrives.</dd>
</dl>
</details>
<details><summary>Making a parts sheet with Vision</summary>
<dl>
<dt><code>vision.describe</code> / StreamDescribe</dt><dd>Describe the layout for someone who cannot see the bench.</dd>
<dt><code>vision.ocr</code> / StreamOcr</dt><dd>Copy the words from the paper label.</dd>
<dt><code>vision.detect</code> / StreamDetect</dt><dd>Draw a labelled box around each part the model recognizes.</dd>
<dt><code>vision.segment</code> / StreamSegment</dt><dd>Use a point or box to select the pixels for a cutout.</dd>
<dt><code>vision.depth</code> / StreamDepth</dt><dd>Estimate which parts sit closer to the camera so a volunteer can separate them from the bench when making a tactile diagram.</dd>
</dl></details>
<details><summary>Managing the models on a shared laptop</summary>

<p>The editor checks <code>GetUseCaseAvailability</code> before it offers automatic captions. <code>CreateSession</code> binds the task to a profile. The editor can call <code>Prewarm</code> to load the profile early. It can close a request to cancel the current caption and keep the session for the next one. The daemon uses request numbers so a late cancellation cannot stop work on the next note. It also accepts requests to cancel active work or end a session.</p>

<p>If a service manual is too long, <code>MeasureRequest</code> helps the client check whether a single chapter will fit. With <code>GetReasoningCapabilities</code>, the editor can check which reasoning options the profile supports. When a model streams reasoning separately, the editor can leave that text out of the repair note.</p>

<p>The volunteer who maintains the laptop uses <code>aileron.Models</code> to inspect runtime manifests and images, browse the catalog or install a profile from a URL. They can cancel a download, assign a profile to a task, or delete a profile. They can also update runtime images or remove unused ones to recover disk space.</p>

<p><code>aileron.Permissions</code> lists and changes grants for each app and capability. <code>aileron.Sessions</code> lists active sessions and can stop one. Both controls run on the host, outside the sandboxed editor.</p>

</details>

The [app developer guide](app-developer-guide.md) explains how to open a session and receive results. The [runtime protocol](runtime-protocol.md) describes the messages a runtime adapter exchanges with the daemon.
