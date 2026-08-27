# Spike: native messaging client for Android Auto and CarPlay

Decision document for Stage 2 of car mode. Stage 1 — the `?car=1` PWA with
speech synthesis, the closed voice grammar, the confirm read-back, voice
spawn, and the offline reply queue — is built and shipping. Its hard limits
are structural: a foregrounded browser tab with the screen awake, and no
head-unit or announcement presence when backgrounded. The native messaging
surfaces (Android Auto message readout, Siri Announce Notifications) are the
only path past those limits without an entitlement, which the milestone rules
out. This spike answers whether that path is real, what it costs, and whether
to take it.

Evidence grade is marked throughout: **[documented]** = official
Google/Apple documentation, **[field]** = forums, issue trackers, secondary
press; hybrid or qualified tags (e.g. [documented/field], [documented,
forum], [field, recent]) mark a claim resting on both grades, or an official
source in an informal venue. Everything here is documentation-and-field-report grade; the questions
the plan of record phrased as "verified on a device" could not be executed in
this research session (no phone, no car) and are carried as the verification
checklist at the end. Likewise "did Stage 1 hold up in real driving" has no
evidence yet — Stage 1 integrated the same day as this spike — so the
recommendation below is conditional on that input, not a substitute for it.

## What the server already provides

The native client would be a shim over the same token-gated HTTP+JSON surface
the PWA uses. Relevant facts:

| Surface | Fact |
|---|---|
| `/api/overview` | per-pane one-sentence `summary` (model-written, template first), top-level `notify:[states]` |
| `/api/prompt` | structured `{question, options[]}` plus `risk: "voice"\|"confirm"\|"desk"` classified server-side, refusal-biased |
| `/api/answer` | refuses voice-origin writes at desk-class prompts (403 `desk-only:` family) |
| `/api/send` | refuses voice-origin sends at confirm-class prompts with 403 body prefixed `confirm-first:` — a published contract a client can key on |
| `/api/spawn` | dictated new work; no server risk gate; the confirm read-back is PWA client code |

Critically, the risk **gate** is server-side but the confirm **cycle** is
not: the read-back, the second affirmative, the closed yes/no grammar, and
the hold expiry all live in the PWA's client code. A native client gets none
of that for free. See "Fidelity" below — this is the largest single finding
of the spike.

## Android Auto: the messaging notification path

**Verdict: viable for a sideloaded single-user app, with babysitting.**

- Android Auto reads aloud and voice-replies any installed app's
  `MessagingStyle` notification that satisfies the technical contract; Play
  review gates distribution, not readout. The contract **[documented]**
  ([notification-messaging guide](https://developer.android.com/training/cars/communication/notification-messaging)):
  `NotificationCompat.MessagingStyle` (device user as `Person`, conversation
  title, timestamped messages), a reply `Action` with
  `SEMANTIC_ACTION_REPLY`, exactly one `RemoteInput`, and a
  `PendingIntent.FLAG_MUTABLE` intent, a mark-as-read `Action`, and the
  `com.google.android.gms.car.application` manifest meta-data with
  `<uses name="notification"/>`. `CarExtender` is legacy — not needed
  **[documented]** ([reference](https://developer.android.com/reference/androidx/core/app/NotificationCompat.CarExtender.UnreadConversation)).
- Sideload path: Android Auto's developer-mode **"Unknown sources"** toggle
  explicitly covers messaging notifications from non-Play apps
  **[documented]** ([testing guide](https://developer.android.com/training/cars/testing)).
  Field reports say the flow still works as of mid-2026 but the toggle can be
  **silently reset by Android Auto app updates** and behavior varies by OEM
  **[field]** ([Android Authority, 2026-07](https://www.androidauthority.com/sideload-apps-android-auto-hidden-feature-3681820/),
  [XDA AA Notification Forwarder thread](https://xdaforums.com/t/app-aa-notification-forwarder.4589389/)).
  The 2025–2026 Android developer-verification program gates APK installs
  phone-wide but exempts ADB installs **[documented]**
  ([Android Developers Blog, 2026-03](https://android-developers.googleblog.com/2026/03/android-developer-verification-rolling-out-to-all-developers.html)).
  Thin spot: most sideload field evidence concerns media apps, not messaging.
- Replies arrive as plain text via
  `RemoteInput.getResultsFromIntent(intent)` **[documented]**
  ([RemoteInput reference](https://developer.android.com/reference/android/app/RemoteInput)).
- Readout: the assistant reads a message under roughly 40 words verbatim;
  longer content gets an opt-in AI summary instead **[documented/field]**
  ([Google support](https://support.google.com/assistant/answer/14524048?hl=en),
  [9to5Google, 2024-02](https://9to5google.com/2024/02/19/android-auto-ai-message-summaries/)).
  The server's one-sentence summaries fit under that limit by design; option
  lists must stay terse to survive readout.
- Gemini replaced Assistant on Android Auto in March 2026 per secondary
  reporting, which consistently frames it as an assistant-engine swap over
  the same notification contract, but no primary source confirms API
  stability. The sideload-toggle field evidence above is post-cutover, not
  readout under Gemini — verify current Gemini messaging-readout behavior on
  the head unit before building **[field]**
  ([9to5Google](https://9to5google.com/2025/12/19/google-assistant-gemini-2026/),
  [phandroid](https://phandroid.com/2025/11/25/say-goodbye-to-assistant-android-auto-goes-gemini-only-in-march-2026/)).
- Delivery without FCM: the standard self-hosted pattern is a foreground
  service holding a persistent connection plus a battery-optimization
  exemption — what ntfy's instant mode and Conversations (XMPP) do; polling
  via WorkManager is Doze-throttled to uselessness for prompt delivery
  **[documented]** ([Doze/App Standby](https://developer.android.com/training/monitoring-device-state/doze-standby)),
  **[field]** ([ntfy #1709](https://github.com/binwiederhier/ntfy/issues/1709)).
  Over the tailnet this is exactly the connection the PWA already holds — no
  new trust boundary, no third-party push relay.
- If ever Play-distributed (not the plan): the "Communication — messaging
  notifications" category requires Tier 2 car-app-quality manual review
  (short-form peer-to-peer messaging only, driver-distraction rules)
  **[documented]** ([car app quality](https://developer.android.com/docs/quality-guidelines/car-app-quality)).

## iOS: Siri Announce Notifications over CarPlay and AirPods

**Verdict: mechanism exists without a CarPlay entitlement, but the operating
costs are structural and one ambiguity is unresolved.**

- Eligibility for Siri announcement is the **Communication Notifications
  capability** (`com.apple.developer.usernotifications.communication` — a
  plain Xcode capability, not a gated program) plus a donated incoming
  `INSendMessageIntent` attached via
  `UNNotificationContent.updating(from:)`; Apple states Siri then announces
  on HomePod, AirPods, and CarPlay **[documented]**
  ([entitlement](https://developer.apple.com/documentation/bundleresources/entitlements/com.apple.developer.usernotifications.communication),
  [WWDC21 session 10091](https://developer.apple.com/videos/play/wwdc2021/10091/)).
  Dictated replies need a `UNTextInputNotificationAction` on the category and
  arrive as ordinary `UNTextInputNotificationResponse.userText`
  **[documented]** ([reference](https://developer.apple.com/documentation/usernotifications/untextinputnotificationresponse)).
  Apple's user docs confirm announce-and-reply over CarPlay and AirPods for
  third-party apps generally **[documented]**
  ([support](https://support.apple.com/en-us/102536)).
- The gated CarPlay entitlements
  ([requesting CarPlay entitlements](https://developer.apple.com/documentation/carplay/requesting-carplay-entitlements))
  govern apps with a CarPlay-screen presence, a separate subsystem. **One
  unresolved yellow flag**: a June 2025 Apple-staff forum reply says "only
  CarPlay apps — apps that have an icon on the CarPlay home screen — may show
  notifications" **[documented, forum]**
  ([thread 789407](https://developer.apple.com/forums/thread/789407)). Most
  plausibly that is the on-screen banner subsystem, not Siri's spoken
  pathway, but no source reconciles the two. Since the milestone rules that
  any answer requiring a CarPlay entitlement is an answer of no, this is the
  single cheapest thing to test on a device before any iOS investment.
- Sideload economics: a free personal team **cannot** hold the Push
  Notifications capability **[field]**
  ([thread 718388](https://developer.apple.com/forums/thread/718388));
  background sockets are suspended **[field]**
  ([thread 750136](https://developer.apple.com/forums/thread/750136));
  `BGAppRefreshTask` is opportunistic by design **[documented]**
  ([BackgroundTasks](https://developer.apple.com/documentation/backgroundtasks)).
  Prompt delivery therefore effectively requires **APNs, hence the paid
  $99/yr account**, hence a server-side APNs sender and a wake path through
  Apple's cloud (mitigable with content-free pushes plus a service extension
  fetching over the tailnet, at more moving parts). Free-team resigns expire
  every 7 days; paid lasts a year **[field]**
  ([AltStore FAQ](https://faq.altstore.io/altstore-classic/your-altstore)).
- Outbound dictation ("send a message to …") is SiriKit's messaging domain —
  works today without review or entitlement, but SiriKit was deprecated at
  WWDC 2026 with reports of no voice traffic from iOS 27 pending App Intents
  migration **[field, recent]**
  ([forum thread 815624](https://developer.apple.com/forums/thread/815624)).
- Readout quality: iOS 18-era Siri often says "sent a long message" instead
  of reading longer content **[field]**
  ([AppleVis thread](https://www.applevis.com/forum/ios-ipados/siri-trying-take-easy-way-out-when-announcing-notifications-ios-18)).
  Short server summaries mitigate, as on Android.

## Fidelity: what the messaging metaphor costs

- **Announcements** survive intact: one pane = one conversation, the
  server's one-sentence summary is the message. Both platforms' readout
  limits (≈40 words / "long message" opt-outs) make the server summary the
  load-bearing text — already true in the PWA.
- **Numbered options** must ride inside the message text and stay terse;
  neither platform renders structured choices in voice readout. Acceptable.
- **The confirm cycle is the real cost.** A messaging notification exposes
  exactly one free-text reply slot with no client grammar. The PWA's closed
  grammar, read-back hold, expiry, and cancel-on-anything-else are all
  client code a native shim would not have. The server today backstops only
  part of it: desk-class answers are refused outright, and confirm-class
  voice sends bounce with `confirm-first:` — but confirm-class **answers**
  pass the server gate on the assumption the client did a read-back. A
  native client must therefore either (a) reimplement the confirm cycle as a
  two-message exchange (reply → app posts a read-back message → second
  affirmative reply actually submits), per platform, or (b) the server
  grows the confirm cycle itself — refuse first-touch confirm-class answers
  the way sends are refused, and accept a short-lived confirmation token so
  any thin client inherits read-back for free. Option (b) is one gate in
  the one place every client routes through, matches the milestone's
  "gate lives in the server" principle, and should precede any native
  client regardless of platform.
- **Refusals** degrade gracefully: a 403 body posted back into the thread as
  an incoming message is announced like anything else.
- **Idempotence and replay** must be rebuilt per client: the PWA's dedup and
  at-least-once queue are client state. The notification model helps
  (updating one conversation re-notifies; a dropped reply intent is simply
  re-spoken by the user) but the same staleness hazards apply.

## Thin-client sketch (Android, the viable half)

One Kotlin app, no agent logic, no risk logic, roughly 1–2k lines:

1. Foreground service holds a long-poll/SSE connection to the existing
   token-gated server over the tailnet (the `/api/stream` or `/api/overview`
   poll the PWA already uses); battery-optimization exemption requested once.
2. Each announceable pane (per `notify` states) becomes a `MessagingStyle`
   conversation; the pane `summary` is the message; dedup keyed on
   pane+prompt identity as the PWA does.
3. `RemoteInput` reply posts with `origin:"voice"` to the same endpoints; a
   403 `desk-only:`/`confirm-first:` body comes back as the next message in
   the thread; with the server-side confirm cycle in place the second
   affirmative reply completes it.
4. A dedicated "new work" conversation covers spawn dictation.

Server changes needed: the confirm-cycle gate above; optionally nothing else
— transport, auth, summaries, risk, and refusal contracts already exist.

## Maintenance cost

The PWA is zero-marginal-cost: one file already in the repo, shipped by the
existing server. Each native client is a second codebase, toolchain,
signing setup, and platform-drift subscription (Gemini cutover on Android;
SiriKit→App Intents, iOS point releases, annual resign on iOS). For a
single-user tool, Android adds one small app and a known babysitting item
(the Unknown sources toggle). iOS adds a paid account, an APNs sender on the
server, an Apple-cloud wake path, and a migration already on the calendar —
a materially worse cost/benefit than the Android half, for the same user.

## Recommendation

Do not build a native client yet; the gating input — Stage 1 used in real
driving — does not exist, and building past it would be paying for limits
that may not matter. Three ordered steps instead. First, drive with Stage 1
and record which parts get used; if the foregrounded-screen-awake constraint
and silent background are tolerable, the answer is "no native client" and
this document is the record. Second, if the limits do bite, file the
server-side confirm-cycle ticket (refuse first-touch confirm-class answers,
short-lived confirmation token) — it hardens the PWA too and is a
precondition for any thin client. Third, build the **Android** client only,
per the sketch above — estimated three to five tickets, one to two weeks
part-time, no store, no entitlement, no new dependency on the server beyond
the confirm gate. iOS native is a **no for now** on cost (paid account, APNs
infrastructure, Apple-cloud wake path, SiriKit churn) plus one unresolved
platform ambiguity; revisit only if the Android client proves the interaction
and the ten-minute CarPlay announce probe below comes back positive.

## On-device verification checklist (the human's half)

The plan of record asks for device-verified answers; this session could not
touch a device. These close the gap, cheapest first:

1. **Stage 1 in real driving** — which parts were used, which ignored; did
   the approval loop earn its complexity or did outbound delegation carry
   the feature? This is the decision's gating input.
2. **Android announce-and-reply** — enable Android Auto developer mode and
   "Unknown sources", sideload any minimal `MessagingStyle`+`RemoteInput`
   test app via ADB, confirm readout and dictated reply on the real head
   unit; note whether the toggle survives the next Android Auto update.
3. **iOS announce probe** — a minimal dev-signed app with only the
   Communication Notifications capability, a locally triggered notification
   with a donated incoming `INSendMessageIntent`: does Siri announce it over
   AirPods, and — the yellow flag — over CarPlay, with no CarPlay
   entitlement anywhere? Also confirms whether a free personal team can hold
   the capability at all (unverified; push capability is known-blocked).

## Sources

Android — [messaging notifications](https://developer.android.com/training/cars/communication/notification-messaging),
[car testing / Unknown sources](https://developer.android.com/training/cars/testing),
[car app quality](https://developer.android.com/docs/quality-guidelines/car-app-quality),
[RemoteInput](https://developer.android.com/reference/android/app/RemoteInput),
[Doze/App Standby](https://developer.android.com/training/monitoring-device-state/doze-standby),
[assistant message summaries](https://support.google.com/assistant/answer/14524048?hl=en),
[developer verification](https://android-developers.googleblog.com/2026/03/android-developer-verification-rolling-out-to-all-developers.html),
[Android Authority sideload guide 2026-07](https://www.androidauthority.com/sideload-apps-android-auto-hidden-feature-3681820/),
[XDA AA Notification Forwarder](https://xdaforums.com/t/app-aa-notification-forwarder.4589389/),
[ntfy #1709](https://github.com/binwiederhier/ntfy/issues/1709),
[9to5Google AI summaries](https://9to5google.com/2024/02/19/android-auto-ai-message-summaries/),
[9to5Google Gemini transition](https://9to5google.com/2025/12/19/google-assistant-gemini-2026/),
[phandroid Gemini-only](https://phandroid.com/2025/11/25/say-goodbye-to-assistant-android-auto-goes-gemini-only-in-march-2026/).

iOS — [communication entitlement](https://developer.apple.com/documentation/bundleresources/entitlements/com.apple.developer.usernotifications.communication),
[WWDC21 10091](https://developer.apple.com/videos/play/wwdc2021/10091/),
[updating(from:)](https://developer.apple.com/documentation/usernotifications/unnotificationcontent/updating(from:)),
[UNTextInputNotificationResponse](https://developer.apple.com/documentation/usernotifications/untextinputnotificationresponse),
[Announce Notifications support](https://support.apple.com/en-us/102536),
[CarPlay entitlements](https://developer.apple.com/documentation/carplay/requesting-carplay-entitlements),
[APNs registration](https://developer.apple.com/documentation/usernotifications/registering-your-app-with-apns),
[BackgroundTasks](https://developer.apple.com/documentation/backgroundtasks),
[forum 789407 (staff, CarPlay notifications)](https://developer.apple.com/forums/thread/789407),
[forum 718388 (free-team push blocked)](https://developer.apple.com/forums/thread/718388),
[forum 750136 (background sockets)](https://developer.apple.com/forums/thread/750136),
[forum 815624 (SiriKit→App Intents)](https://developer.apple.com/forums/thread/815624),
[AltStore FAQ (resign intervals)](https://faq.altstore.io/altstore-classic/your-altstore),
[AppleVis iOS 18 announce behavior](https://www.applevis.com/forum/ios-ipados/siri-trying-take-easy-way-out-when-announcing-notifications-ios-18).
