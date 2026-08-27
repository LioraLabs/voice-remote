//! The car-mode block, exercised the way `assets.rs` exercises the
//! notification block: extract it by its own delimiters and hand it to Node
//! with the browser globals it needs stubbed out.

use std::process::Command;

// the block is bounded the same way the notification block is,
// so a test can pull just this much of the page out and run it without a
// browser.
fn car_source() -> String {
    let page =
        String::from_utf8_lossy(ayeaye::assets::bytes("app.html").expect("the app is embedded"))
            .into_owned();
    page.split_once(
        "// ---- car mode -------------------------------------------------------------\n",
    )
    .and_then(|(_, rest)| {
        rest.split_once(
            "// ---- recording ------------------------------------------------------------\n",
        )
    })
    .map(|(source, _)| source.to_string())
    .expect("the car mode block is bounded")
}

// The page's own `paneLabel` body and `STATE_LABEL` wording, held here as
// the one copy the stub below and the drift check further down both read --
// so a change to either in the shipped page fails a test and names the
// stub that needs to follow it, instead of the hand-copy in `dom_stub`
// quietly going stale.
const PANE_LABEL_BODY: &str =
    "return p.session + ':' + (p.name && p.name !== p.cmd ? p.name : p.window);";
const STATE_LABEL_LITERAL: &str = "{working:'working', running:'tool running',
                      waiting:'waiting on you', delegating:'agents working',
                      blocked:'needs you', gone:'gone'}";

// A drift check for the two hand-copies above: if the page's `paneLabel` or
// `STATE_LABEL` wording ever changes, this fails and names the stub in
// `dom_stub` that needs to follow it -- nothing else here would notice.
#[test]
fn dom_stub_pane_label_and_state_label_match_the_shipped_page() {
    let page =
        String::from_utf8_lossy(ayeaye::assets::bytes("app.html").expect("the app is embedded"))
            .into_owned();
    assert!(
        page.contains(PANE_LABEL_BODY),
        "the stub's paneLabel body has drifted from the shipped page's own paneLabel"
    );
    assert!(
        page.contains(STATE_LABEL_LITERAL),
        "the stub's STATE_LABEL wording has drifted from the shipped page's own STATE_LABEL"
    );
}

// Every collaborator the block reaches outside itself: the DOM elements it
// wires up at load, the pane state (`sel`/`rec`/`busy`/`panes`/`voiceOK`)
// `startRec`/`paneLabel` normally own, and the WebAudio/speech globals a
// browser would provide. `#draft`/`#actions` throw on lookup, so any case
// that reaches them — car mode is never supposed to — fails loudly instead
// of quietly passing.
//
// `paneLabel`'s body and `STATE_LABEL`'s wording are substituted in from the
// consts above rather than written here a second time -- `.replace` instead
// of `format!` so the JS's own `{`/`}` never has to be escaped for it.
const DOM_STUB_TEMPLATE: &str = r#"
function makeEl(){
  const classes = new Set();
  return {
    classList: {
      add: c => classes.add(c),
      remove: c => classes.delete(c),
      contains: c => classes.has(c),
      toggle: (c, on) => {
        const want = on === undefined ? !classes.has(c) : on;
        if(want) classes.add(c); else classes.delete(c);
        return want;
      },
    },
    dataset: {}, style: {}, textContent: '', disabled: false, onclick: null, hidden: false,
  };
}
const carBody = makeEl();
const elements = {};
const document = {
  body: carBody,
  querySelector: s => {
    if(s === '#draft' || s === '#actions')
      throw new Error('car mode reached the draft/review path: ' + s);
    return elements[s] || (elements[s] = makeEl());
  },
  addEventListener: () => {},
};
const $ = s => document.querySelector(s);

const beepFreqs = [];
function AudioContext(){
  this.currentTime = 0;
  this.createOscillator = () => {
    const osc = { frequency: {value: 0}, connect(){}, start(){ beepFreqs.push(osc.frequency.value); }, stop(){} };
    return osc;
  };
  this.createGain = () => ({ gain: {value: 0}, connect(){} });
  this.destination = {};
}

const spoken = [];
function SpeechSynthesisUtterance(text){ this.text = text; }
const speechSynthesis = {
  speak: u => spoken.push(u.text),
  cancel: () => { throw new Error('speechSynthesis.cancel must never be called'); },
};
const window = { speechSynthesis };

const navigator = {};
let sel = null, rec = null, busy = false, panes = [], voiceOK = true;
let startRecCalls = 0, stopRecCalls = 0;
function paneLabel(p){ __PANE_LABEL_BODY__ }
function startRec(){ startRecCalls++; rec = {}; }
function stopRec(){ stopRecCalls++; rec = null; }
// Declared outside the car block in the shipped page (it is shared with the
// card grid's own render), so the harness has to supply it the same way it
// supplies every other collaborator the block reaches outside itself.
const STATE_LABEL = __STATE_LABEL_LITERAL__;
"#;

fn dom_stub() -> String {
    DOM_STUB_TEMPLATE
        .replace("__PANE_LABEL_BODY__", PANE_LABEL_BODY)
        .replace("__STATE_LABEL_LITERAL__", STATE_LABEL_LITERAL)
}

fn location_js(search: &str) -> String {
    format!(
        "const location = {{ search: {}, href: {} }};\n",
        serde_json::to_string(search).unwrap(),
        serde_json::to_string(&format!("https://ayeaye.local/{search}")).unwrap()
    )
}

fn storage_js(initial: Option<&str>) -> String {
    let seed = match initial {
        Some(v) => format!(
            "_store['ayeaye-car'] = {};\n",
            serde_json::to_string(v).unwrap()
        ),
        None => String::new(),
    };
    format!(
        "const _store = {{}};\n{seed}const localStorage = {{\n\
           getItem: k => Object.prototype.hasOwnProperty.call(_store, k) ? _store[k] : null,\n\
           setItem: (k, v) => {{ _store[k] = String(v); }},\n\
           removeItem: k => {{ delete _store[k]; }},\n\
         }};\n"
    )
}

fn throwing_storage_js() -> &'static str {
    r#"
const localStorage = {
  getItem: () => { throw new Error('blocked'); },
  setItem: () => { throw new Error('blocked'); },
  removeItem: () => { throw new Error('blocked'); },
};
"#
}

fn no_fetch_js() -> &'static str {
    "const fetch = async () => { throw new Error('unexpected fetch'); };\n"
}

fn wrap_source(source: &str, setup: &str, assertions: &str) -> String {
    let source = serde_json::to_string(source).unwrap();
    format!(
        "{setup}\neval({source});\n(async()=>{{\n{assertions}\n}})().catch(error=>{{console.error(error);process.exitCode=1}});\n"
    )
}

fn wrap(setup: &str, assertions: &str) -> String {
    wrap_source(&car_source(), setup, assertions)
}

// `msg` lives outside the car block -- it is the footer's own status line,
// hidden by car mode's CSS rather than moved -- so a case that needs it
// alongside the car block has to pull it out the same way `car_source` pulls
// the block out: by its own unique anchors in the shipped page.
fn msg_source() -> String {
    let page =
        String::from_utf8_lossy(ayeaye::assets::bytes("app.html").expect("the app is embedded"))
            .into_owned();
    let start = page
        .find("let msgT = null;\nfunction msg(t, err){\n")
        .expect("msg is findable by its own declaration");
    let end = page[start..]
        .find("\nfunction connUI(")
        .map(|at| start + at)
        .expect("msg ends before connUI begins");
    page[start..end].to_string()
}

fn run(js: String) {
    let output = Command::new("node")
        .args(["-e", &js])
        .output()
        .expect("Node runs the shipped car mode block");
    assert!(
        output.status.success(),
        "car mode case failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

// ?car=1 enters and remembers the choice.
#[test]
fn car_mode_query_param_enters_and_persists() {
    let setup = format!(
        "{}\n{}\n{}\n{}\n",
        dom_stub(),
        location_js("?car=1"),
        storage_js(None),
        no_fetch_js()
    );
    run(wrap(
        &setup,
        r#"
if(!document.body.classList.contains('car')) throw new Error('car=1 did not add the body class');
if(_store['ayeaye-car'] !== '1') throw new Error('car=1 was not persisted');
"#,
    ));
}

// ?car=0 leaves and clears the remembered choice.
#[test]
fn car_mode_query_param_zero_clears() {
    let setup = format!(
        "{}\n{}\n{}\n{}\n",
        dom_stub(),
        location_js("?car=0"),
        storage_js(Some("1")),
        no_fetch_js()
    );
    run(wrap(
        &setup,
        r#"
if(document.body.classList.contains('car')) throw new Error('car=0 left the body class on');
if('ayeaye-car' in _store) throw new Error('car=0 did not clear the stored choice');
"#,
    ));
}

// no param at all restores whatever was last remembered.
#[test]
fn car_mode_restores_from_storage_without_a_query_param() {
    let setup = format!(
        "{}\n{}\n{}\n{}\n",
        dom_stub(),
        location_js(""),
        storage_js(Some("1")),
        no_fetch_js()
    );
    run(wrap(
        &setup,
        r#"
if(!document.body.classList.contains('car')) throw new Error('a stored choice was not restored with no query param');
"#,
    ));
}

// a localStorage that throws must not take the whole page with
// it; it just means car mode cannot be remembered this time.
#[test]
fn car_mode_defaults_to_normal_when_storage_throws() {
    let setup = format!(
        "{}\n{}\n{}\n{}\n",
        dom_stub(),
        location_js(""),
        throwing_storage_js(),
        no_fetch_js()
    );
    run(wrap(
        &setup,
        r#"
if(document.body.classList.contains('car')) throw new Error('a throwing localStorage should default to normal mode, not crash into car mode');
"#,
    ));
}

// the capture target beeps higher on start and lower on stop, so
// a driver who never looks at the screen still knows the microphone state.
#[test]
fn car_talk_beeps_a_higher_tone_on_start_and_a_lower_one_on_stop() {
    let setup = format!(
        "{}\n{}\n{}\n{}\n",
        dom_stub(),
        location_js(""),
        storage_js(None),
        no_fetch_js()
    );
    run(wrap(
        &setup,
        r#"
await $('#carTalk').onclick();
if(startRecCalls !== 1) throw new Error('tapping the idle target did not start a recording');
if(beepFreqs.length !== 1) throw new Error('no start cue was played');
await $('#carTalk').onclick();
if(stopRecCalls !== 1) throw new Error('tapping the recording target did not stop it');
if(beepFreqs.length !== 2) throw new Error('no stop cue was played');
if(beepFreqs[0] === beepFreqs[1]) throw new Error('start and stop cues sound the same');
if(beepFreqs[1] >= beepFreqs[0]) throw new Error('the stop cue should be the lower tone');
"#,
    ));
}

// a blocked microphone must not cue "listening" or paint the button red:
// `startRec` only sets `rec` once `getUserMedia` actually granted it, and
// the cue and the class have to follow that rather than assume it.
#[test]
fn car_talk_does_not_cue_or_paint_red_when_the_microphone_is_refused() {
    let setup = format!(
        "{}\nfunction startRec(){{ startRecCalls++; }}\n{}\n{}\n{}\n",
        dom_stub(),
        location_js(""),
        storage_js(None),
        no_fetch_js()
    );
    run(wrap(
        &setup,
        r#"
await $('#carTalk').onclick();
if(startRecCalls !== 1) throw new Error('tapping the idle target did not attempt to start a recording');
if(beepFreqs.length !== 0) throw new Error('a refused microphone must not cue "listening"');
if($('#carTalk').classList.contains('rec')) throw new Error('a refused microphone must not paint the button red');
"#,
    ));
}

// the capture target says "thinking" and refuses another tap while a
// dictation is in flight, so an ignored tap is not a silent mystery -- and
// it recovers once the round trip clears.
#[test]
fn car_talk_shows_thinking_and_is_disabled_while_busy() {
    let setup = format!(
        "{}\n{}\n{}\n{}\n",
        dom_stub(),
        location_js("?car=1"),
        storage_js(None),
        no_fetch_js()
    );
    run(wrap(
        &setup,
        r#"
carObserve({panes: [{id: 'p', state: 'working', session: 's', window: '1', name: '', cmd: ''}]});
busy = true;
carTalkRender();
if($('#carTalk').textContent !== 'thinking…') throw new Error('the busy target does not say "thinking"');
if(!$('#carTalk').disabled) throw new Error('the busy target should refuse another tap');
busy = false;
carTalkRender();
if($('#carTalk').textContent !== 'talk') throw new Error('the target did not recover to "talk" once busy cleared');
if($('#carTalk').disabled) throw new Error('the target should be tappable again once busy cleared');
"#,
    ));
}

// dictation lands straight on the pane in car mode: no draft, no
// review, just the outcome spoken back.
#[test]
fn car_send_posts_to_send_with_voice_origin_and_speaks_sent_on_ok() {
    let setup = format!(
        "{}\n{}\n{}\n{}\n",
        dom_stub(),
        location_js(""),
        storage_js(None),
        r#"
const fetchCalls = [];
const fetch = async (url, opts) => {
  fetchCalls.push({url, opts});
  return { ok: true, status: 200, json: async () => ({}) };
};
"#
    );
    run(wrap(
        &setup,
        r#"
sel = 'pane-1';
await carSend('turn left at the light');
if(fetchCalls.length !== 1) throw new Error('carSend did not call fetch exactly once');
if(fetchCalls[0].url !== '/api/send') throw new Error('carSend posted to the wrong endpoint');
const body = JSON.parse(fetchCalls[0].opts.body);
if(body.pane !== 'pane-1' || body.text !== 'turn left at the light' || body.enter !== true || body.origin !== 'voice')
  throw new Error('carSend sent the wrong body: ' + fetchCalls[0].opts.body);
if(spoken.length !== 1 || spoken[0] !== 'sent')
  throw new Error('a successful send should speak "sent", got ' + JSON.stringify(spoken));
"#,
    ));
}

// the server's refusal (desk-class prompt, unreadable screen) is
// heard, not shown: there is no screen being watched to show it on.
#[test]
fn car_send_speaks_the_servers_refusal_on_403() {
    let setup = format!(
        "{}\n{}\n{}\n{}\n",
        dom_stub(),
        location_js(""),
        storage_js(None),
        r#"
const fetch = async () => ({ ok: false, status: 403,
  json: async () => ({error: 'desk-only: this prompt cannot be answered by voice'}) });
"#
    );
    run(wrap(
        &setup,
        r#"
sel = 'pane-1';
await carSend('yes approve');
if(spoken.length !== 1 || spoken[0] !== 'desk-only: this prompt cannot be answered by voice')
  throw new Error('a 403 refusal should be spoken verbatim, got ' + JSON.stringify(spoken));
"#,
    ));
}

// any other failure, including the network simply not answering,
// is just "failed" -- there is no error object to read from safely.
#[test]
fn car_send_speaks_failed_on_a_network_error() {
    let setup = format!(
        "{}\n{}\n{}\n{}\n",
        dom_stub(),
        location_js(""),
        storage_js(None),
        "const fetch = async () => { throw new Error('offline'); };\n"
    );
    run(wrap(
        &setup,
        r#"
sel = 'pane-1';
await carSend('anything');
if(spoken.length !== 1 || spoken[0] !== 'failed')
  throw new Error('a network failure should speak "failed", got ' + JSON.stringify(spoken));
"#,
    ));
}

// Shared setup for every carSend case that has a prompt up: the DOM stub,
// car mode on via `?car=1` (`carObserve` is a no-op otherwise), empty
// storage, `P()` for building pane objects, and whatever fetch stub the
// case needs (a recording stub, `no_fetch_js()`, a 403, or a throw).
fn car_answer_setup(fetch_stub: &str) -> String {
    format!(
        "{}\n{}\n{}\n{}\n{}\n",
        dom_stub(),
        location_js("?car=1"),
        storage_js(None),
        fetch_stub,
        pane_helper_js()
    )
}

// The claude- and codex-shaped option lists the grammar cases below answer
// against, defined once in JS so both a digit/word/ordinal number and an
// affirmative/negative direction can be exercised on each shape, plus
// `setPrompt`, which is how every case below puts a pane at a prompt.
// `carPane` is declared with `let` inside the car-mode block itself, so it
// is a binding private to that block's own scope -- assigning to a
// same-named identifier from outside it (as directly setting `carPane =`
// in these assertions would) only creates an unrelated global, invisible to
// the closures under test. Routing through `carObserve`, itself part of
// that scope, is what actually reaches it -- the same seam
// `car_observe_follows_the_top_pane_except_mid_capture` above already uses.
const CAR_ANSWER_OPTION_LISTS: &str = r#"
const claudeOptions = [
  {key:'1', label:'Yes'},
  {key:'2', label:"Yes, and don't ask again for this session"},
  {key:'3', label:"No, and tell Claude what to do differently"},
];
const codexOptions = [
  {key:'1', label:'Yes, proceed'},
  {key:'2', label:'No, keep as is'},
];
function setPrompt(options, risk){
  carObserve({panes: [P('p', 'blocked', {prompt: {question: 'q', options, risk}})]});
}
"#;

// Every grammar form the spec requires -- digit, number word, ordinal, an
// "option"/"number"-prefixed number, and the affirmative/negative
// vocabularies resolving to the first matching label -- routed through
// `carSend` and landing on `/api/answer`, never `/api/send`, with the
// outcome spoken informationally before "sent".
#[test]
fn car_answer_grammar_forms_post_to_answer_with_the_matched_key() {
    let setup = car_answer_setup(
        r#"
const fetchCalls = [];
const fetch = async (url, opts) => {
  fetchCalls.push({url, opts});
  return { ok: true, status: 200, json: async () => ({}) };
};
"#,
    );
    run(wrap(
        &setup,
        &format!(
            r#"
{CAR_ANSWER_OPTION_LISTS}
async function expectAnswer(options, utterance, expectedKey, expectedLabel){{
  setPrompt(options, 'voice');
  fetchCalls.length = 0;
  spoken.length = 0;
  await carSend(utterance);
  if(fetchCalls.length !== 1)
    throw new Error('expected exactly one fetch for ' + JSON.stringify(utterance) + ', got ' + fetchCalls.length);
  if(fetchCalls[0].url !== '/api/answer')
    throw new Error('carAnswer posted to the wrong endpoint for ' + utterance + ': ' + fetchCalls[0].url);
  const body = JSON.parse(fetchCalls[0].opts.body);
  if(body.pane !== 'p' || body.key !== expectedKey || body.origin !== 'voice')
    throw new Error('wrong /api/answer body for ' + JSON.stringify(utterance) + ': ' + fetchCalls[0].opts.body);
  if(spoken.length !== 2)
    throw new Error('expected a read-back then "sent" for ' + utterance + ', got ' + JSON.stringify(spoken));
  if(!spoken[0].includes(expectedKey) || !spoken[0].includes(expectedLabel))
    throw new Error('the read-back did not name the chosen option for ' + utterance + ': ' + spoken[0]);
  if(spoken[1] !== 'sent')
    throw new Error('expected "sent" spoken for ' + utterance + ', got ' + JSON.stringify(spoken));
}}

// digit, word, ordinal, option-prefixed number
await expectAnswer(claudeOptions, '1', '1', 'Yes');
await expectAnswer(claudeOptions, 'one', '1', 'Yes');
await expectAnswer(claudeOptions, 'first', '1', 'Yes');
await expectAnswer(claudeOptions, 'option two', '2', "Yes, and don't ask again for this session");
await expectAnswer(claudeOptions, 'number 3', '3', 'No, and tell Claude what to do differently');
// affirmative / negative -> first matching label
await expectAnswer(claudeOptions, 'yes', '1', 'Yes');
await expectAnswer(claudeOptions, 'confirm', '1', 'Yes');
await expectAnswer(claudeOptions, 'no', '3', 'No, and tell Claude what to do differently');
await expectAnswer(claudeOptions, 'negative', '3', 'No, and tell Claude what to do differently');
// the same forms against a differently shaped (2-option) list
await expectAnswer(codexOptions, '2', '2', 'No, keep as is');
await expectAnswer(codexOptions, 'second', '2', 'No, keep as is');
await expectAnswer(codexOptions, 'yes', '1', 'Yes, proceed');
await expectAnswer(codexOptions, 'no', '2', 'No, keep as is');
"#
        ),
    ));
}

// Everything outside the closed grammar -- empty text, a number past the
// option list, an open-ended sentence, the two confusable neighbors the spec
// calls out by name, and an utterance naming both directions at once -- gets
// a re-ask that names the valid range, and never touches the network:
// `no_fetch_js()` makes any stray fetch call fail the test outright.
#[test]
fn car_answer_reasks_without_a_fetch_when_the_grammar_does_not_match() {
    let setup = car_answer_setup(no_fetch_js());
    run(wrap(
        &setup,
        &format!(
            r#"
{CAR_ANSWER_OPTION_LISTS}
setPrompt(claudeOptions, 'voice');
const reask = 'say a number from one to three, yes, or no';
const utterances = ['', 'nine', 'please go ahead and help me out here', 'go', 'do', 'yes no'];
for(const utterance of utterances){{
  spoken.length = 0;
  await carSend(utterance);
  if(spoken.length !== 1 || spoken[0] !== reask)
    throw new Error('expected a re-ask for ' + JSON.stringify(utterance) + ', got ' + JSON.stringify(spoken));
}}
"#
        ),
    ));
}

// A desk-class verdict, and any verdict this page has never heard of, are
// refused aloud before the grammar is even consulted -- no fetch, no matter
// what was said.
#[test]
fn car_answer_refuses_desk_and_unrecognized_risk_with_no_fetch() {
    let setup = car_answer_setup(no_fetch_js());
    run(wrap(
        &setup,
        &format!(
            r#"
{CAR_ANSWER_OPTION_LISTS}
const deskPhrase = 'this needs the desk — nothing to answer while driving.';
for(const risk of ['desk', 'made-up']){{
  setPrompt(claudeOptions, risk);
  spoken.length = 0;
  await carSend('yes');
  if(spoken.length !== 1 || spoken[0] !== deskPhrase)
    throw new Error('expected the desk phrase for risk ' + risk + ', got ' + JSON.stringify(spoken));
}}
"#
        ),
    ));
}

// The server's refusal on `/api/answer` is spoken verbatim, the same as it
// is on `/api/send`.
#[test]
fn car_answer_speaks_the_servers_refusal_on_403() {
    let setup = car_answer_setup(
        r#"
const fetch = async () => ({ ok: false, status: 403,
  json: async () => ({error: 'desk-only: this prompt cannot be answered by voice'}) });
"#,
    );
    run(wrap(
        &setup,
        &format!(
            r#"
{CAR_ANSWER_OPTION_LISTS}
setPrompt(claudeOptions, 'voice');
await carSend('yes');
if(spoken.length !== 2 || spoken[1] !== 'desk-only: this prompt cannot be answered by voice')
  throw new Error('a 403 refusal should be spoken verbatim, got ' + JSON.stringify(spoken));
"#
        ),
    ));
}

// A thrown fetch -- the network simply not answering -- is just "failed",
// the same as it is on `/api/send`.
#[test]
fn car_answer_speaks_failed_on_a_network_error() {
    let setup = car_answer_setup("const fetch = async () => { throw new Error('offline'); };\n");
    run(wrap(
        &setup,
        &format!(
            r#"
{CAR_ANSWER_OPTION_LISTS}
setPrompt(claudeOptions, 'voice');
await carSend('yes');
if(spoken.length !== 2 || spoken[1] !== 'failed')
  throw new Error('a network failure should speak "failed", got ' + JSON.stringify(spoken));
"#
        ),
    ));
}

// `confirm`-class prompts route the match to the hold skeleton: the
// read-back is spoken, and the skeleton is structurally incapable of
// sending -- `no_fetch_js()` fails the test outright if it ever tried.
#[test]
fn car_answer_confirm_risk_speaks_a_readback_and_never_sends() {
    let setup = car_answer_setup(no_fetch_js());
    run(wrap(
        &setup,
        &format!(
            r#"
{CAR_ANSWER_OPTION_LISTS}
setPrompt(claudeOptions, 'confirm');
await carSend('yes');
if(spoken.length !== 1) throw new Error('expected exactly one read-back, got ' + JSON.stringify(spoken));
if(!spoken[0].includes('Yes')) throw new Error('the read-back did not name the matched option: ' + spoken[0]);
"#
        ),
    ));
}

// The full confirm cycle: the first utterance only reads back (naming the
// option, plus how to confirm and how to cancel) and sends nothing; the
// second affirmative utterance is what actually posts the held answer,
// exactly once, to `/api/answer`.
#[test]
fn car_confirm_holds_then_a_second_affirmative_sends_the_held_answer() {
    let setup = car_answer_setup(
        r#"
const fetchCalls = [];
const fetch = async (url, opts) => {
  fetchCalls.push({url, opts});
  return { ok: true, status: 200, json: async () => ({}) };
};
"#,
    );
    run(wrap(
        &setup,
        &format!(
            r#"
{CAR_ANSWER_OPTION_LISTS}
setPrompt(claudeOptions, 'confirm');
await carSend('2');
if(fetchCalls.length !== 0) throw new Error('the first utterance must not send, got ' + fetchCalls.length + ' fetch calls');
if(spoken.length !== 1) throw new Error('expected exactly one read-back, got ' + JSON.stringify(spoken));
if(!spoken[0].includes("Yes, and don't ask again for this session"))
  throw new Error('the read-back did not name the chosen option: ' + spoken[0]);
if(!spoken[0].toLowerCase().includes('yes') || !spoken[0].toLowerCase().includes('no'))
  throw new Error('the read-back did not say how to confirm and how to cancel: ' + spoken[0]);

await carSend('yes');
if(fetchCalls.length !== 1) throw new Error('the second affirmative should post exactly once, got ' + fetchCalls.length);
if(fetchCalls[0].url !== '/api/answer') throw new Error('the held answer posted to the wrong endpoint: ' + fetchCalls[0].url);
const body = JSON.parse(fetchCalls[0].opts.body);
if(body.pane !== 'p' || body.key !== '2' || body.origin !== 'voice')
  throw new Error('wrong /api/answer body for the held send: ' + fetchCalls[0].opts.body);
if(spoken[spoken.length - 1] !== 'sent')
  throw new Error('expected "sent" spoken after the held answer posted, got ' + JSON.stringify(spoken));
"#
        ),
    ));
}

// A negative reply cancels the hold aloud, sends nothing, and clears the
// hold outright: a later utterance is parsed afresh through the grammar --
// holding the newly matched option again -- rather than being read as
// another reply to the answer that was just cancelled.
#[test]
fn car_confirm_hold_cancels_on_a_negative_reply_and_a_later_utterance_parses_afresh() {
    let setup = car_answer_setup(no_fetch_js());
    run(wrap(
        &setup,
        &format!(
            r#"
{CAR_ANSWER_OPTION_LISTS}
setPrompt(claudeOptions, 'confirm');
await carSend('2');
spoken.length = 0;
await carSend('no');
if(spoken.length !== 1 || spoken[0] !== 'cancelled')
  throw new Error('a negative reply should cancel, got ' + JSON.stringify(spoken));

spoken.length = 0;
await carSend('2');
if(spoken.length !== 1) throw new Error('a later match should hold again, got ' + JSON.stringify(spoken));
if(!spoken[0].includes("Yes, and don't ask again for this session"))
  throw new Error('the later hold did not read back the freshly matched option: ' + spoken[0]);
carExpire(); // release the timer this second hold armed, rather than leave it pending
"#
        ),
    ));
}

// Cancellation is not just what a negative says -- anything outside the
// grammar (a confusable neighbor, an open sentence, silence) cancels just as
// easily, because a driver should never have to get the cancel word exactly
// right to avoid an answer being sent.
#[test]
fn car_confirm_hold_cancels_on_an_unrecognized_reply() {
    let setup = car_answer_setup(no_fetch_js());
    run(wrap(
        &setup,
        &format!(
            r#"
{CAR_ANSWER_OPTION_LISTS}
setPrompt(claudeOptions, 'confirm');
await carSend('1');
spoken.length = 0;
await carSend('go');
if(spoken.length !== 1 || spoken[0] !== 'cancelled')
  throw new Error('an unrecognized reply should cancel just as a negative one does, got ' + JSON.stringify(spoken));
"#
        ),
    ));
}

// A held answer nobody confirms expires on its own, audibly, and never
// sends -- and a "yes" arriving after that has nothing left to confirm: it
// re-enters the grammar and holds the yes-labelled option fresh, rather
// than reaching back for the answer that already expired.
#[test]
fn car_confirm_hold_expires_audibly_and_never_sends() {
    let setup = car_answer_setup(no_fetch_js());
    run(wrap(
        &setup,
        &format!(
            r#"
{CAR_ANSWER_OPTION_LISTS}
setPrompt(claudeOptions, 'confirm');
await carSend('1');
spoken.length = 0;
carExpire();
if(spoken.length !== 1 || !spoken[0].includes('expired'))
  throw new Error('expiry should be spoken and include "expired", got ' + JSON.stringify(spoken));

spoken.length = 0;
await carSend('yes');
if(spoken.length !== 1) throw new Error('an expired hold should not send on a later "yes", got ' + JSON.stringify(spoken));
if(!spoken[0].includes('Yes')) throw new Error('the later "yes" should hold the yes-labelled option again: ' + spoken[0]);
"#
        ),
    ));
}

// The pane and key a hold sends to are pinned at hold time: a board
// retarget between the two utterances (the same kind `carObserve` performs
// on every poll) must not redirect the send to whatever pane is current by
// the time the second reply lands.
#[test]
fn car_confirm_hold_pins_the_pane_at_hold_time_against_a_later_retarget() {
    let setup = car_answer_setup(
        r#"
const fetchCalls = [];
const fetch = async (url, opts) => {
  fetchCalls.push({url, opts});
  return { ok: true, status: 200, json: async () => ({}) };
};
"#,
    );
    run(wrap(
        &setup,
        &format!(
            r#"
{CAR_ANSWER_OPTION_LISTS}
carObserve({{panes: [P('a', 'blocked', {{prompt: {{question: 'q', options: claudeOptions, risk: 'confirm'}}}})]}});
await carSend('1');
if(fetchCalls.length !== 0) throw new Error('the first utterance must not send');

carObserve({{panes: [P('b', 'blocked', {{prompt: {{question: 'q2', options: codexOptions, risk: 'voice'}}}})]}});

await carSend('yes');
if(fetchCalls.length !== 1) throw new Error('the second affirmative should still post exactly once');
const body = JSON.parse(fetchCalls[0].opts.body);
if(body.pane !== 'a') throw new Error('the held send followed the retarget instead of staying pinned to the original pane: ' + fetchCalls[0].opts.body);
if(body.key !== '1') throw new Error('the held send did not use the key pinned at hold time: ' + fetchCalls[0].opts.body);
"#
        ),
    ));
}

// The server's refusal on a confirmed held send is spoken verbatim, the
// same as an immediate `voice` answer's -- `carPress` is the same code path
// either way.
#[test]
fn car_confirm_hold_speaks_the_servers_refusal_on_403_after_confirming() {
    let setup = car_answer_setup(
        r#"
const fetch = async () => ({ ok: false, status: 403,
  json: async () => ({error: 'desk-only: this prompt cannot be answered by voice'}) });
"#,
    );
    run(wrap(
        &setup,
        &format!(
            r#"
{CAR_ANSWER_OPTION_LISTS}
setPrompt(claudeOptions, 'confirm');
await carSend('1');
spoken.length = 0;
await carSend('yes');
if(spoken.length !== 1 || spoken[0] !== 'desk-only: this prompt cannot be answered by voice')
  throw new Error('a 403 refusal on the held send should be spoken verbatim, got ' + JSON.stringify(spoken));
"#
        ),
    ));
}

// A thrown fetch on a confirmed held send is just "failed", never reported
// as sent when delivery could not be confirmed.
#[test]
fn car_confirm_hold_speaks_failed_on_a_network_error_after_confirming() {
    let setup = car_answer_setup("const fetch = async () => { throw new Error('offline'); };\n");
    run(wrap(
        &setup,
        &format!(
            r#"
{CAR_ANSWER_OPTION_LISTS}
setPrompt(claudeOptions, 'confirm');
await carSend('1');
spoken.length = 0;
await carSend('yes');
if(spoken.length !== 1 || spoken[0] !== 'failed')
  throw new Error('a network failure on the held send should speak "failed", got ' + JSON.stringify(spoken));
"#
        ),
    ));
}

// the current pane follows the server's ordering, except while a
// recording or a send is already in flight, and an empty overview disables
// the target instead of aiming it at nothing.
#[test]
fn car_observe_follows_the_top_pane_except_mid_capture() {
    let setup = format!(
        "{}\n{}\n{}\n{}\n",
        dom_stub(),
        location_js("?car=1"),
        storage_js(None),
        no_fetch_js()
    );
    run(wrap(
        &setup,
        r#"
sel = 'old';
rec = {};
carObserve({panes: [{id: 'new', state: 'blocked', session: 's', window: '1', name: '', cmd: ''}]});
if(sel !== 'old') throw new Error('car mode switched panes while a recording was in flight');
rec = null;
carObserve({panes: [{id: 'new', state: 'blocked', session: 's', window: '1', name: '', cmd: ''}]});
if(sel !== 'new') throw new Error('car mode did not follow the top pane once recording finished');
if($('#carLabel').textContent !== 's:1') throw new Error('the current pane label was not rendered');
if($('#carState').textContent !== 'needs you') throw new Error('the blocked state was not worded "needs you"');
// The recorder has already cleared `rec` -- as `MediaRecorder.onstop` does
// -- but the /api/dictate round trip it kicked off is still in flight, with
// only `busy` marking that. A poll landing in exactly this gap must neither
// retarget `sel` nor repaint the frozen label/state out from under it.
busy = true;
carObserve({panes: [{id: 'newer', state: 'waiting', session: 't', window: '2', name: '', cmd: ''}]});
if(sel !== 'new') throw new Error('car mode retargeted mid-dictate-round-trip while only busy was set');
if($('#carLabel').textContent !== 's:1') throw new Error('the frozen pane label changed while busy');
if($('#carState').textContent !== 'needs you') throw new Error('the frozen pane state changed while busy');
busy = false;
carObserve({panes: [{id: 'newer', state: 'waiting', session: 't', window: '2', name: '', cmd: ''}]});
if(sel !== 'newer') throw new Error('car mode did not follow the top pane once busy cleared');
carObserve({panes: []});
if($('#carLabel').textContent !== 'no agents') throw new Error('an empty overview should show the no-agents state');
if(!$('#carTalk').disabled) throw new Error('the target should be disabled with no agents');
"#,
    ));
}

// every failure upstream of `carSend` -- mic blocked, no audio
// captured, a dictate error, a timeout, a network failure -- routes through
// `msg`, which car mode's CSS hides outright: without this, the driver hears
// the stop beep and then nothing.
#[test]
fn a_dictate_error_in_car_mode_is_spoken() {
    let setup = format!(
        "{}\n{}\n{}\n{}\n",
        dom_stub(),
        location_js("?car=1"),
        storage_js(None),
        no_fetch_js()
    );
    let source = format!("{}\n{}", msg_source(), car_source());
    run(wrap_source(
        &source,
        &setup,
        r#"
msg('microphone blocked — needs https and permission', true);
if(spoken.length !== 1 || spoken[0] !== 'microphone blocked — needs https and permission')
  throw new Error('a car-mode error should be spoken, got ' + JSON.stringify(spoken));
"#,
    ));
}

// leaving car mode must not leave `?car=1` in the URL to re-enter on the
// next reload, and must give up whatever wake lock it was holding.
#[test]
fn car_leave_strips_the_car_param_and_releases_the_wake_lock() {
    let setup = format!(
        "{}\n{}\n{}\n{}\n{}\n",
        dom_stub(),
        location_js("?car=1"),
        storage_js(None),
        no_fetch_js(),
        r#"
const historyCalls = [];
const history = { replaceState: (s, t, url) => { historyCalls.push(String(url)); } };
let wakeLockReleased = false;
navigator.wakeLock = { request: async () => ({ release: async () => { wakeLockReleased = true; } }) };
"#
    );
    run(wrap(
        &setup,
        r#"
await new Promise(resolve => setImmediate(resolve));   // let carWakeLock's request settle
carLeave();
if(document.body.classList.contains('car')) throw new Error('carLeave left the body class on');
if(historyCalls.length !== 1) throw new Error('carLeave did not rewrite the URL');
if(historyCalls[0].includes('car=1')) throw new Error('carLeave left ?car=1 in the URL: ' + historyCalls[0]);
if(!wakeLockReleased) throw new Error('carLeave did not release the wake lock');
"#,
    ));
}

// A pane object with the fields the sweep and the wording read, filled with
// harmless defaults so each announcement case only has to say what it's
// actually varying.
fn pane_helper_js() -> &'static str {
    r#"
function P(id, state, extra){
  return Object.assign({id, session:'s', window:'1', name:'', cmd:'claude', kind:'claude',
    last:'', prompt:null, summary:null, state}, extra || {});
}
"#
}

// The field names `P()`'s object literal defines, held once so the drift
// check below and this list can never say two different things about what
// `P()` writes.
const PANE_HELPER_FIELDS: &[&str] = &[
    "id", "session", "window", "name", "cmd", "kind", "last", "prompt", "summary", "state",
];
// `prompt`'s own nested shape, which `P()` never spells out itself -- it only
// ever sets `prompt` to `null` or to whatever a case's `extra` supplies --
// so these are pinned below only against the real wire, not against `P()`'s
// own text.
const PANE_HELPER_PROMPT_FIELDS: &[&str] = &["question", "options", "risk"];

// `P()` fabricates the overview card's wire shape by hand; this pins both
// halves of that fabrication to the real thing. First, that `P()`'s own
// object literal still spells every field in `PANE_HELPER_FIELDS` -- a
// rename inside `P()` with the const left behind fails here. Second, that a
// real card rendered through the public core API -- the same shape
// `overview.rs`'s own tests build -- still carries every one of those field
// names plus `prompt`'s nested `question`/`options`/`risk`, so a rename on
// the ayeaye-core side fails here too, instead of the two silently drifting
// apart.
#[test]
fn pane_helper_fields_match_the_real_card_wire_shape() {
    for field in PANE_HELPER_FIELDS {
        assert!(
            pane_helper_js().contains(field),
            "P() no longer defines the {field:?} field: {}",
            pane_helper_js()
        );
    }

    use ayeaye_core::overview::{Card, body};
    use ayeaye_core::peer::{HostName, PaneId};
    use ayeaye_core::prompt::{Choice, Prompt};
    use ayeaye_core::session::Kind;
    use ayeaye_core::session::status::{State, Status};
    use ayeaye_core::tmux::Pane;
    use std::collections::BTreeSet;

    let host = HostName::new("desktop").expect("a host name");
    let pane = Pane {
        id: PaneId::new(host.clone(), "%1").expect("a pane id"),
        session: "s".to_string(),
        window: "1".to_string(),
        name: "".to_string(),
        cmd: "claude".to_string(),
        active: false,
    };
    let mut card = Card::of(
        pane,
        Some((
            Kind::Claude,
            "abcd1234".to_string(),
            Status {
                state: State::Blocked,
                age: Some(1),
                last: String::new(),
            },
        )),
        Some(Prompt {
            question: "proceed?".to_string(),
            options: vec![Choice {
                key: "1".to_string(),
                label: "Yes".to_string(),
            }],
        }),
    );
    card.summary = Some("model wrote the one-liner".to_string());

    let rendered = body(
        &host,
        &[card],
        true,
        &BTreeSet::from([State::Blocked]),
        None,
    );

    for field in PANE_HELPER_FIELDS
        .iter()
        .chain(PANE_HELPER_PROMPT_FIELDS.iter())
    {
        let needle = format!("\"{field}\":");
        assert!(
            rendered.contains(&needle),
            "P() emits {field:?} but the real card wire shape does not: {rendered}"
        );
    }
}

fn car_setup() -> String {
    format!(
        "{}\n{}\n{}\n{}\n{}\n",
        dom_stub(),
        location_js("?car=1"),
        storage_js(None),
        no_fetch_js(),
        pane_helper_js()
    )
}

// a transition into blocked announces exactly once; the identical next poll
// (same state, same question) is silent.
#[test]
fn car_announce_fires_once_on_transition_into_blocked_then_falls_silent() {
    run(wrap(
        &car_setup(),
        r#"
carObserve({panes: [P('p', 'working')], notify: ['blocked', 'waiting']});
if(spoken.length !== 0) throw new Error('a first sighting must record silently, got ' + JSON.stringify(spoken));
carObserve({panes: [P('p', 'blocked', {prompt: {question: 'proceed?', options: [], risk: 'voice'}})], notify: ['blocked', 'waiting']});
if(spoken.length !== 1) throw new Error('the transition into blocked should announce exactly once, got ' + JSON.stringify(spoken));
carObserve({panes: [P('p', 'blocked', {prompt: {question: 'proceed?', options: [], risk: 'voice'}})], notify: ['blocked', 'waiting']});
if(spoken.length !== 1) throw new Error('the identical next poll should stay silent, got ' + JSON.stringify(spoken));
"#,
    ));
}

// entering car mode over a board that is already blocked announces nothing
// -- there is no transition, only a first sighting. The same pane still
// announces once it recovers and blocks again.
#[test]
fn car_announce_is_silent_on_first_sight_of_an_already_blocked_pane() {
    run(wrap(
        &car_setup(),
        r#"
carObserve({panes: [P('p', 'blocked', {prompt: {question: 'q', options: [], risk: 'voice'}})], notify: ['blocked']});
if(spoken.length !== 0) throw new Error('a board already blocked on the first poll must not announce, got ' + JSON.stringify(spoken));
carObserve({panes: [P('p', 'working')], notify: ['blocked']});
if(spoken.length !== 0) throw new Error('recovering to working must not announce, got ' + JSON.stringify(spoken));
carObserve({panes: [P('p', 'blocked', {prompt: {question: 'q', options: [], risk: 'voice'}})], notify: ['blocked']});
if(spoken.length !== 1) throw new Error('blocking again after recovering should announce, got ' + JSON.stringify(spoken));
"#,
    ));
}

// dedup is by identity (state + question) alone, never by summary text: a
// summary maturing from the template to the model's sentence under the same
// question must not re-announce, but a second question while still blocked
// must.
#[test]
fn car_announce_ignores_summary_changes_but_hears_a_new_question() {
    run(wrap(
        &car_setup(),
        r#"
carObserve({panes: [P('p', 'working')], notify: ['blocked']});
carObserve({panes: [P('p', 'blocked', {prompt: {question: 'q', options: [], risk: 'voice'}, summary: null})], notify: ['blocked']});
if(spoken.length !== 1) throw new Error('the transition into blocked should have announced once, got ' + JSON.stringify(spoken));
carObserve({panes: [P('p', 'blocked', {prompt: {question: 'q', options: [], risk: 'voice'}, summary: 'model wrote the one-liner'})], notify: ['blocked']});
if(spoken.length !== 1) throw new Error('a summary upgrade under the same identity must not re-announce, got ' + JSON.stringify(spoken));
carObserve({panes: [P('p', 'blocked', {prompt: {question: 'q2', options: [], risk: 'voice'}, summary: 'model wrote the one-liner'})], notify: ['blocked']});
if(spoken.length !== 2) throw new Error('a second question in an already-blocked pane should announce, got ' + JSON.stringify(spoken));
"#,
    ));
}

// a transition into a state absent from `notify` is silent; the identical
// transition is heard once that state is in `notify`.
#[test]
fn car_announce_respects_the_notify_array() {
    run(wrap(
        &car_setup(),
        r#"
carObserve({panes: [P('p', 'working')], notify: ['blocked']});
carObserve({panes: [P('p', 'waiting')], notify: ['blocked']});
if(spoken.length !== 0) throw new Error('a transition into a state outside notify must stay silent, got ' + JSON.stringify(spoken));
carObserve({panes: [P('p2', 'working')], notify: ['blocked', 'waiting']});
carObserve({panes: [P('p2', 'waiting')], notify: ['blocked', 'waiting']});
if(spoken.length !== 1) throw new Error('the same transition should announce once waiting is in notify, got ' + JSON.stringify(spoken));
"#,
    ));
}

// working panes and plain shells (state null) are never announced, no
// matter how many polls repeat them unchanged -- checked alongside a pane
// that does transition into blocked, so a sweep that announced nothing at
// all (rather than one that correctly filters state) still fails this.
#[test]
fn car_announce_never_fires_for_working_or_shell_panes() {
    run(wrap(
        &car_setup(),
        r#"
carObserve({panes: [P('w', 'working')], notify: ['blocked', 'waiting']});
carObserve({panes: [P('w', 'working')], notify: ['blocked', 'waiting']});
carObserve({panes: [P('s', null)], notify: ['blocked', 'waiting']});
carObserve({panes: [P('s', null)], notify: ['blocked', 'waiting']});
carObserve({panes: [P('p', 'working')], notify: ['blocked', 'waiting']});
carObserve({panes: [P('p', 'blocked', {prompt: {question: 'q', options: [], risk: 'voice'}})], notify: ['blocked', 'waiting']});
if(spoken.length !== 1) throw new Error('working and shell panes must never announce, and the one real transition should have, got ' + JSON.stringify(spoken));
"#,
    ));
}

// two panes arriving blocked in the same poll queue two utterances in
// arrival order -- speechSynthesis's own queue is the serialization, and the
// stub throws if anything ever calls cancel.
#[test]
fn car_announce_queues_two_arrivals_in_order_without_cancelling() {
    run(wrap(
        &car_setup(),
        r#"
carObserve({panes: [P('a', 'working', {window: '1'}), P('b', 'working', {window: '2'})], notify: ['blocked']});
carObserve({panes: [
  P('a', 'blocked', {window: '1', prompt: {question: 'qa', options: [], risk: 'voice'}}),
  P('b', 'blocked', {window: '2', prompt: {question: 'qb', options: [], risk: 'voice'}})
], notify: ['blocked']});
if(spoken.length !== 2) throw new Error('both arrivals should have announced, got ' + JSON.stringify(spoken));
if(!spoken[0].includes('s:1')) throw new Error('the first arrival should be spoken first, got ' + JSON.stringify(spoken));
if(!spoken[1].includes('s:2')) throw new Error('the second arrival should be spoken second, got ' + JSON.stringify(spoken));
"#,
    ));
}

// the three risk phrasings, verbatim -- desk explicitly closed off, and an
// unknown risk value gets the same closed-off phrasing by the refusal bias.
// A waiting pane with no prompt carries no risk phrase at all.
#[test]
fn car_announce_wordings_match_the_risk_verdict() {
    run(wrap(
        &car_setup(),
        r#"
carObserve({panes: [P('v', 'working')], notify: ['blocked']});
carObserve({panes: [P('v', 'blocked', {prompt: {question: 'q', options: [], risk: 'voice'}})], notify: ['blocked']});
if(!spoken[spoken.length-1].endsWith('you can answer now.'))
  throw new Error('voice risk phrasing wrong: ' + spoken[spoken.length-1]);

carObserve({panes: [P('c', 'working')], notify: ['blocked']});
carObserve({panes: [P('c', 'blocked', {prompt: {question: 'q', options: [], risk: 'confirm'}})], notify: ['blocked']});
if(!spoken[spoken.length-1].endsWith('you can answer after confirming.'))
  throw new Error('confirm risk phrasing wrong: ' + spoken[spoken.length-1]);

carObserve({panes: [P('d', 'working')], notify: ['blocked']});
carObserve({panes: [P('d', 'blocked', {prompt: {question: 'q', options: [], risk: 'desk'}})], notify: ['blocked']});
if(!spoken[spoken.length-1].endsWith('this needs the desk — nothing to answer while driving.'))
  throw new Error('desk risk phrasing wrong: ' + spoken[spoken.length-1]);

carObserve({panes: [P('u', 'working')], notify: ['blocked']});
carObserve({panes: [P('u', 'blocked', {prompt: {question: 'q', options: [], risk: 'made-up'}})], notify: ['blocked']});
if(!spoken[spoken.length-1].endsWith('this needs the desk — nothing to answer while driving.'))
  throw new Error('an unrecognized risk value should read as desk-only, got ' + spoken[spoken.length-1]);

carObserve({panes: [P('n', 'working')], notify: ['blocked', 'waiting']});
carObserve({panes: [P('n', 'waiting')], notify: ['blocked', 'waiting']});
const last = spoken[spoken.length-1];
if(last !== 'claude in s:1 — is waiting for you')
  throw new Error('a waiting pane with no prompt must carry no risk phrase, got ' + JSON.stringify(last));
"#,
    ));
}

// a transition arriving mid-capture (rec or busy holding the current-pane
// follow) is still announced exactly once, and `sel` stays frozen on the
// pane the driver is mid-word with.
#[test]
fn car_announce_still_fires_mid_capture_while_sel_stays_frozen() {
    run(wrap(
        &car_setup(),
        r#"
sel = 'old';
rec = {};
carObserve({panes: [P('p', 'working')], notify: ['blocked']});
if(sel !== 'old') throw new Error('sel moved on the seeding poll');
carObserve({panes: [P('p', 'blocked', {prompt: {question: 'q', options: [], risk: 'voice'}})], notify: ['blocked']});
if(spoken.length !== 1) throw new Error('a transition mid-capture should still announce exactly once, got ' + JSON.stringify(spoken));
if(sel !== 'old') throw new Error('sel should stay frozen mid-capture, got ' + sel);
carObserve({panes: [P('p', 'blocked', {prompt: {question: 'q', options: [], risk: 'voice'}})], notify: ['blocked']});
if(spoken.length !== 1) throw new Error('the identical next poll mid-capture should stay silent, got ' + JSON.stringify(spoken));
"#,
    ));
}

// a pane that disappears from a poll and returns blocked seeds silently on
// return, matching the daemon's own Seen drop -- it is a first sighting
// again, not a transition.
#[test]
fn car_announce_reseeds_silently_when_a_pane_returns() {
    run(wrap(
        &car_setup(),
        r#"
carObserve({panes: [P('p', 'working')], notify: ['blocked']});
carObserve({panes: [P('p', 'blocked', {prompt: {question: 'q', options: [], risk: 'voice'}})], notify: ['blocked']});
if(spoken.length !== 1) throw new Error('the initial transition into blocked should have announced once, got ' + JSON.stringify(spoken));
carObserve({panes: []});
carObserve({panes: [P('p', 'blocked', {prompt: {question: 'q', options: [], risk: 'voice'}})], notify: ['blocked']});
if(spoken.length !== 1) throw new Error('a pane returning blocked after dropping out should reseed silently, got ' + JSON.stringify(spoken));
"#,
    ));
}

// carKey's dedup key is the first 120 *code points* of the question, per
// Array.from -- not the first 120 UTF-16 code units, which for astral
// characters (a surrogate pair each) is a different cut point. The question
// here is 120 emoji (one code point, two UTF-16 units each) followed by a
// plain-ASCII tail, so a naive `.slice(0,120)` on the raw string would only
// reach the 60th emoji, while `Array.from(...).slice(0,120)` reaches exactly
// the emoji block and none of the tail. A change inside that emoji block --
// including one a UTF-16-unit cut would have missed -- must re-announce; a
// change in the tail beyond it must not.
#[test]
fn car_announce_120_code_point_cap_ignores_changes_past_it_and_hears_changes_within_it() {
    run(wrap(
        &car_setup(),
        r#"
const base = Array.from({length: 120}, () => '\u{1F600}').join('') + 'x'.repeat(50);
if(Array.from(base).length !== 170) throw new Error('test setup: expected 170 code points');

carObserve({panes: [P('p', 'working')], notify: ['blocked']});
carObserve({panes: [P('p', 'blocked', {prompt: {question: base, options: [], risk: 'voice'}})], notify: ['blocked']});
if(spoken.length !== 1) throw new Error('a question over 120 code points should still announce once, got ' + JSON.stringify(spoken));

// code point 125 sits in the ASCII tail, past the cap -- must not re-announce.
const beyond = Array.from(base);
beyond[125] = 'Z';
carObserve({panes: [P('p', 'blocked', {prompt: {question: beyond.join(''), options: [], risk: 'voice'}})], notify: ['blocked']});
if(spoken.length !== 1) throw new Error('a change past code point 120 re-announced, got ' + JSON.stringify(spoken));

// code point 90 is an emoji inside the cap -- a UTF-16-unit cut (~60 emoji)
// would have missed it, but the code-point cap must still hear it.
const within = Array.from(base);
within[90] = 'Z';
carObserve({panes: [P('p', 'blocked', {prompt: {question: within.join(''), options: [], risk: 'voice'}})], notify: ['blocked']});
if(spoken.length !== 2) throw new Error('a change within the first 120 code points did not re-announce, got ' + JSON.stringify(spoken));
"#,
    ));
}

// the parts that don't need a browser to check: the class
// selectors that hide the reading-dependent views, the viewport-unit sizing
// on the capture target, the entry notice, the leave control and the wake
// lock request.
#[test]
fn car_mode_css_hides_reading_views_and_shows_the_required_copy() {
    let page =
        String::from_utf8_lossy(ayeaye::assets::bytes("app.html").expect("the app is embedded"))
            .into_owned();

    // Anchored on the car-mode CSS section's own comment, rather than a later
    // use of the words "car mode" in the page's script, and bounded to the
    // stylesheet it sits at the end of -- so this reads the actual rules
    // rather than a fixed-width guess at where they end. Extracted up front
    // so the hide-list check below can be bounded to it too, rather than
    // matching a selector anywhere in the whole page.
    let car_css_start = page
        .find("/* ---- car mode")
        .expect("a car mode CSS section exists");
    let car_css_end = page[car_css_start..]
        .find("</style>")
        .map(|at| car_css_start + at)
        .expect("the car CSS section ends before the stylesheet does");
    let car_css = &page[car_css_start..car_css_end];

    // The exact selector list that one `display:none` rule hides, not just
    // each selector appearing somewhere in the page -- a selector that
    // drifted into some other rule, or dropped off this one, fails here
    // instead of passing on a stray match elsewhere.
    assert!(
        car_css.contains(
            "body.car header,body.car #notificationSetup,body.car #modes,\n  \
             body.car #ov,body.car #out,body.car #tx,body.car #txask,\n  \
             body.car footer{display:none}"
        ),
        "car mode's reading-dependent views are not all hidden by one display:none rule: {car_css}"
    );

    assert!(
        page.contains("id=\"carLeave\""),
        "no leave-car-mode control"
    );
    assert!(
        page.contains("leave car mode"),
        "the leave control is not worded 'leave car mode'"
    );
    assert!(
        page.contains("mount the phone")
            && page.contains("app in front")
            && page.contains("screen stay awake"),
        "the entry notice does not cover the known limits (mounted phone, app in front, screen awake)"
    );
    assert!(
        page.contains("navigator.wakeLock.request('screen')"),
        "car mode never requests a wake lock"
    );

    assert!(
        car_css.contains("#carTalk{")
            && car_css.contains("min-height:45vh")
            && car_css.contains("min-width:60vw"),
        "the capture target's viewport-unit sizing rules are missing or changed"
    );
}

// ---- dictated agent spawn ---------------------------------------------------
// `carSpawn` and `carNewRec` are declared with `let` inside the eval'd car
// block itself, not in the setup that surrounds it -- so unlike `sel`/`rec`/
// `busy` (all declared in `dom_stub`'s setup, and directly readable/writable
// from a test body) they are only reachable through the functions the block
// exposes: `$('#carNew').onclick()` to enter or continue the flow, and
// `carDictated(text)` standing in for what a finished capture would hand it,
// exactly the way existing tests call `carSend` directly rather than driving
// a real recording through `sendClip`.

// A recording fetch stub shared by the spawn-flow tests below: `/api/projects`
// serves whatever project list the test supplies, `/api/spawn` serves whatever
// response the test supplies, and anything else fails the test loudly rather
// than hanging.
fn spawn_fetch_js(projects_json: &str, spawn_response_js: &str) -> String {
    format!(
        r#"
const fetchCalls = [];
const fetch = async (url, opts) => {{
  fetchCalls.push({{url, opts}});
  if(String(url).startsWith('/api/projects')) return {{ ok: true, status: 200, json: async () => ({projects_json}) }};
  if(url === '/api/spawn') return {spawn_response_js};
  throw new Error('unexpected fetch: ' + url);
}};
"#
    )
}

// requirement 1: the representative utterance, against a projects list
// containing the real ayeaye repo, ends -- after an affirmative reply -- in
// exactly one POST to /api/spawn with the right dir, agent, and a prompt
// that is the brief (words after the matched span, the one leading filler
// and one leading connective trimmed, everything else kept verbatim). The
// expected brief is written here as a literal, not produced by running the
// parser.
#[test]
fn a_dictated_brief_resolves_and_spawns_with_the_right_dir_agent_and_prompt() {
    let setup = format!(
        "{}\n{}\n{}\n{}\n{}\nlet agent = 'claude';\n",
        dom_stub(),
        location_js("?car=1"),
        storage_js(None),
        timer_stub_js(),
        spawn_fetch_js(
            r#"{projects: [{dir: '/home/alex/dev/ayeaye', short: '~/dev/ayeaye', session: null, exists: true}]}"#,
            r#"{ ok: true, status: 200, json: async () => ({pane: 'p1', session: 's1', created: 'window', agent: 'claude'}) }"#,
        )
    );
    run(wrap(
        &setup,
        r#"
await $('#carNew').onclick();
await carDictated('start an agent on the ayeaye repo and have it look into the notification buffering');
await carDictated('yes');
const spawnCalls = fetchCalls.filter(c => c.url === '/api/spawn');
if(spawnCalls.length !== 1) throw new Error('expected exactly one spawn POST, got ' + spawnCalls.length);
const body = JSON.parse(spawnCalls[0].opts.body);
if(body.dir !== '/home/alex/dev/ayeaye') throw new Error('wrong dir: ' + JSON.stringify(body));
if(body.agent !== 'claude') throw new Error('wrong agent: ' + JSON.stringify(body));
if(body.prompt !== 'have it look into the notification buffering')
  throw new Error('wrong prompt: ' + JSON.stringify(body));
"#,
    ));
}

// requirement 2: lenient matching -- case and word-split ("Aye Aye" for
// `ayeaye`) and a hyphenated basename split across two spoken words ("pi
// scheduler" for `pi-scheduler`) both resolve to the right project.
#[test]
fn lenient_matching_finds_a_case_folded_and_a_hyphen_split_project_name() {
    let setup = format!(
        "{}\n{}\n{}\n{}\n{}\nlet agent = 'claude';\n",
        dom_stub(),
        location_js("?car=1"),
        storage_js(None),
        timer_stub_js(),
        spawn_fetch_js(
            r#"{projects: [
              {dir: '/home/x/ayeaye', short: '~/x/ayeaye', session: null, exists: true},
              {dir: '/home/x/pi-scheduler', short: '~/x/pi-scheduler', session: null, exists: true}
            ]}"#,
            r#"{ ok: true, status: 200, json: async () => ({pane: 'p1', session: 's1', created: 'window', agent: 'claude'}) }"#,
        )
    );
    run(wrap(
        &setup,
        r#"
await $('#carNew').onclick();
await carDictated('Aye Aye look at the logs');
await carDictated('yes');
rec = null;   // the mic has fully stopped between the two dictations
await $('#carNew').onclick();
await carDictated('pi scheduler restart the worker');
await carDictated('yes');
const spawnCalls = fetchCalls.filter(c => c.url === '/api/spawn');
if(spawnCalls.length !== 2) throw new Error('expected two spawn POSTs, got ' + spawnCalls.length);
if(JSON.parse(spawnCalls[0].opts.body).dir !== '/home/x/ayeaye')
  throw new Error('"Aye Aye" did not resolve to the ayeaye project: ' + spawnCalls[0].opts.body);
if(JSON.parse(spawnCalls[1].opts.body).dir !== '/home/x/pi-scheduler')
  throw new Error('"pi scheduler" did not resolve to the pi-scheduler project: ' + spawnCalls[1].opts.body);
"#,
    ));
}

// requirement 3: two rows that both match the same utterance ("foo" and
// "foobar", both hit by "foo bar...") ask which one rather than guessing,
// naming both candidates and posting nothing; a follow-up naming just one of
// them resolves and reuses the brief kept from the first pass, unmodified,
// in the eventual spawn POST.
#[test]
fn an_ambiguous_match_asks_and_a_followup_reuses_the_kept_brief() {
    let setup = format!(
        "{}\n{}\n{}\n{}\n{}\nlet agent = 'claude';\n",
        dom_stub(),
        location_js("?car=1"),
        storage_js(None),
        timer_stub_js(),
        spawn_fetch_js(
            r#"{projects: [
              {dir: '/home/x/foo', short: '~/x/foo', session: null, exists: true},
              {dir: '/home/y/foobar', short: '~/y/foobar', session: null, exists: true}
            ]}"#,
            r#"{ ok: true, status: 200, json: async () => ({pane: 'p1', session: 's1', created: 'window', agent: 'claude'}) }"#,
        )
    );
    run(wrap(
        &setup,
        r#"
await $('#carNew').onclick();
await carDictated('foo bar do the migration');
if(fetchCalls.some(c => c.url === '/api/spawn')) throw new Error('an ambiguous match must not spawn');
const asked = spoken[spoken.length - 1];
if(!asked.includes('~/x/foo') || !asked.includes('~/y/foobar'))
  throw new Error('the ambiguity question did not name both candidates: ' + JSON.stringify(asked));
await $('#carNew').onclick();
await carDictated('foobar');
await carDictated('yes');
const spawnCalls = fetchCalls.filter(c => c.url === '/api/spawn');
if(spawnCalls.length !== 1) throw new Error('expected exactly one spawn POST, got ' + spawnCalls.length);
const body = JSON.parse(spawnCalls[0].opts.body);
if(body.dir !== '/home/y/foobar') throw new Error('the followup did not resolve to foobar: ' + JSON.stringify(body));
if(body.prompt !== 'foo bar do the migration')
  throw new Error('the followup did not reuse the kept brief: ' + JSON.stringify(body));
"#,
    ));
}

// requirement 4: nothing in the utterance matches any project -- asked about
// rather than guessed, offering the nearest candidates by name, and nothing
// is posted to /api/spawn.
#[test]
fn an_unresolved_utterance_asks_offering_nearest_candidates_and_does_not_spawn() {
    let setup = format!(
        "{}\n{}\n{}\n{}\n{}\nlet agent = 'claude';\n",
        dom_stub(),
        location_js("?car=1"),
        storage_js(None),
        timer_stub_js(),
        spawn_fetch_js(
            r#"{projects: [
              {dir: '/home/x/ayeaye', short: '~/x/ayeaye', session: null, exists: true},
              {dir: '/home/x/dashboard', short: '~/x/dashboard', session: null, exists: true}
            ]}"#,
            r#"{ ok: true, status: 200, json: async () => ({pane: 'p1', session: 's1', created: 'window', agent: 'claude'}) }"#,
        )
    );
    run(wrap(
        &setup,
        r#"
await $('#carNew').onclick();
await carDictated('check on mars rover status');
if(fetchCalls.some(c => c.url === '/api/spawn')) throw new Error('an unresolved match must not spawn');
const asked = spoken[spoken.length - 1];
if(!asked.includes('ayeaye') || !asked.includes('dashboard'))
  throw new Error('the unresolved question did not offer the nearest candidates by name: ' + JSON.stringify(asked));
"#,
    ));
}

// requirement 5: once resolved, the read-back is spoken (short name, brief,
// ending "say yes to start"); an affirmative reply spawns, the success
// sentence names the session and what was created, and `sel` becomes the
// returned pane.
#[test]
fn the_readback_is_spoken_and_an_affirmative_reply_spawns_and_speaks_success() {
    let setup = format!(
        "{}\n{}\n{}\n{}\n{}\nlet agent = 'claude';\n",
        dom_stub(),
        location_js("?car=1"),
        storage_js(None),
        timer_stub_js(),
        spawn_fetch_js(
            r#"{projects: [{dir: '/home/p/toolkit', short: '~/p/toolkit', session: null, exists: true}]}"#,
            r#"{ ok: true, status: 200, json: async () => ({pane: 'pane-9', session: 'sess-3', created: 'window', agent: 'claude'}) }"#,
        )
    );
    run(wrap(
        &setup,
        r#"
await $('#carNew').onclick();
await carDictated('toolkit fix the login bug');
const readback = spoken[spoken.length - 1];
if(!readback.includes('~/p/toolkit')) throw new Error('the read-back does not name the project: ' + JSON.stringify(readback));
if(!readback.includes('fix the login bug')) throw new Error('the read-back does not carry the brief: ' + JSON.stringify(readback));
if(!readback.endsWith('say yes to start')) throw new Error('the read-back does not end "say yes to start": ' + JSON.stringify(readback));
await carDictated('yes');
const spawnCalls = fetchCalls.filter(c => c.url === '/api/spawn');
if(spawnCalls.length !== 1) throw new Error('expected exactly one spawn POST, got ' + spawnCalls.length);
const success = spoken[spoken.length - 1];
if(!success.includes('sess-3')) throw new Error('the success sentence does not name the session: ' + JSON.stringify(success));
if(!success.includes('window')) throw new Error('the success sentence does not say what was created: ' + JSON.stringify(success));
if(sel !== 'pane-9') throw new Error('sel did not become the returned pane, got ' + sel);
"#,
    ));
}

// requirement 6: a non-affirmative reply cancels without ever posting to
// /api/spawn, and a later dictation with the spawn flow cleared goes to
// carSend (i.e. /api/send) exactly as it did before this feature existed.
#[test]
fn a_non_affirmative_reply_cancels_and_a_later_dictation_falls_back_to_send() {
    let setup = format!(
        "{}\n{}\n{}\n{}\n{}\nlet agent = 'claude';\n",
        dom_stub(),
        location_js("?car=1"),
        storage_js(None),
        timer_stub_js(),
        r#"
const fetchCalls = [];
const fetch = async (url, opts) => {
  fetchCalls.push({url, opts});
  if(String(url).startsWith('/api/projects'))
    return { ok: true, status: 200, json: async () => ({projects: [{dir: '/home/p/toolkit', short: '~/p/toolkit', session: null, exists: true}]}) };
  if(url === '/api/spawn') throw new Error('cancellation must never reach spawn');
  if(url === '/api/send') return { ok: true, status: 200, json: async () => ({}) };
  throw new Error('unexpected fetch: ' + url);
};
"#
    );
    run(wrap(
        &setup,
        r#"
await $('#carNew').onclick();
await carDictated('toolkit fix the thing');
await carDictated('no, never mind');
if(spoken[spoken.length - 1] !== 'cancelled')
  throw new Error('a non-affirmative reply should speak "cancelled", got ' + JSON.stringify(spoken));
if(fetchCalls.some(c => c.url === '/api/spawn')) throw new Error('cancellation must not spawn');
sel = 'pane-1';
await carDictated('hello pane');
const sendCalls = fetchCalls.filter(c => c.url === '/api/send');
if(sendCalls.length !== 1) throw new Error('a dictation after cancellation should fall back to carSend, got ' + JSON.stringify(fetchCalls));
"#,
    ));
}

// requirement 7: both a spawn failure ({error: "..."}) and a thrown fetch
// are surfaced through `msg(t, true)`, which is what car mode's own CSS
// leans on to speak everything the driver can't read off the screen.
#[test]
fn a_spawn_error_response_and_a_thrown_fetch_are_both_spoken_through_msg() {
    let setup = format!(
        "{}\n{}\n{}\n{}\nlet agent = 'claude';\nlet spawnMode = 'error';\n{}\n",
        dom_stub(),
        location_js("?car=1"),
        storage_js(None),
        timer_stub_js(),
        r#"
const fetchCalls = [];
const fetch = async (url, opts) => {
  fetchCalls.push({url, opts});
  if(String(url).startsWith('/api/projects'))
    return { ok: true, status: 200, json: async () => ({projects: [{dir: '/home/p/toolkit', short: '~/p/toolkit', session: null, exists: true}]}) };
  if(url === '/api/spawn'){
    if(spawnMode === 'throw') throw new Error('offline');
    return { ok: false, status: 500, json: async () => ({error: 'quota exceeded'}) };
  }
  throw new Error('unexpected fetch: ' + url);
};
"#
    );
    let source = format!("{}\n{}", msg_source(), car_source());
    run(wrap_source(
        &source,
        &setup,
        r#"
await $('#carNew').onclick();
await carDictated('toolkit fix the thing');
await carDictated('yes');
if(spoken[spoken.length - 1] !== 'quota exceeded')
  throw new Error('a spawn error response should be spoken verbatim, got ' + JSON.stringify(spoken));

spawnMode = 'throw';
rec = null;   // the mic has fully stopped between the two dictations
await $('#carNew').onclick();
await carDictated('toolkit fix another thing');
await carDictated('yes');
if(spoken[spoken.length - 1] !== 'failed to start the agent')
  throw new Error('a thrown spawn fetch should be spoken as a failure, got ' + JSON.stringify(spoken));
"#,
    ));
}

// ---- brief capture bounds ---------------------------------------------------
// `setTimeout`/`clearTimeout` are plain globals the eval'd car block reaches
// through its enclosing scope, exactly like `fetch` -- so a test can shadow
// them here to record every (delay, cb) pair instead of scheduling anything
// for real, and fire a cap by hand instead of waiting out a two-minute mic.
// `timers` holds only what is still pending (a cleared entry is spliced
// out); `clearTimeoutCalls` logs every id `clearTimeout` was ever called
// with, cleared or not, so a test can check what a stop path actually did.
fn timer_stub_js() -> &'static str {
    r#"
const timers = [];
const clearTimeoutCalls = [];
let nextTimerId = 1;
function setTimeout(cb, delay){
  const id = nextTimerId++;
  timers.push({id, delay, cb});
  return id;
}
function clearTimeout(id){
  clearTimeoutCalls.push(id);
  const at = timers.findIndex(t => t.id === id);
  if(at !== -1) timers.splice(at, 1);
}
"#
}

fn car_new_setup() -> String {
    format!(
        "{}\n{}\n{}\n{}\n{}\n",
        dom_stub(),
        location_js("?car=1"),
        storage_js(None),
        no_fetch_js(),
        timer_stub_js()
    )
}

// starting a brief capture registers exactly one auto-stop timer, and its
// delay is long enough to tolerate a pause mid-thought -- minutes of open
// mic, not seconds. Nothing else about the start touches the clock.
#[test]
fn car_new_start_registers_exactly_one_cap_timer_with_a_pause_tolerant_delay() {
    run(wrap(
        &car_new_setup(),
        r#"
await $('#carNew').onclick();
if(timers.length !== 1) throw new Error('expected exactly one timer registered by the capture start, got ' + timers.length);
if(timers[0].delay < 60000) throw new Error('the cap delay is not pause-tolerant (>=60000ms), got ' + timers[0].delay);
"#,
    ));
}

// the cap firing while still recording behaves exactly like a manual tap:
// it stops the capture, plays the (lower) stop cue, and re-renders the
// button out of its recording state.
#[test]
fn car_new_cap_firing_stops_the_capture_like_a_manual_tap() {
    run(wrap(
        &car_new_setup(),
        r#"
await $('#carNew').onclick();
if(!$('#carNew').classList.contains('rec')) throw new Error('the button did not render into its recording state');
if(beepFreqs.length !== 1) throw new Error('starting the capture should have played exactly one cue, got ' + JSON.stringify(beepFreqs));
timers[0].cb();
if(stopRecCalls !== 1) throw new Error('the cap did not stop the recording, stopRecCalls=' + stopRecCalls);
if(beepFreqs.length !== 2) throw new Error('the cap did not play a cue, got ' + JSON.stringify(beepFreqs));
if(beepFreqs[1] >= beepFreqs[0]) throw new Error('the cap should play the lower stop cue, got ' + JSON.stringify(beepFreqs));
if($('#carNew').classList.contains('rec')) throw new Error('the button is still rendered as recording after the cap fired');
if($('#carNew').textContent === 'recording') throw new Error('the button text is still "recording" after the cap fired');
"#,
    ));
}

// a manual stop clears the pending cap timer, so it can never fire late into
// a later capture: the timer is gone from the pending set, clearTimeout was
// called with its id, and even calling the stale callback by hand afterward
// -- as if a clear had somehow raced a fire -- is a no-op.
#[test]
fn car_new_manual_stop_clears_the_cap_timer() {
    run(wrap(
        &car_new_setup(),
        r#"
await $('#carNew').onclick();
const first = timers[0];
await $('#carNew').onclick();   // manual stop, rec still truthy
if(timers.length !== 0) throw new Error('the cap timer is still pending after a manual stop');
if(!clearTimeoutCalls.includes(first.id)) throw new Error('clearTimeout was never called with the started timer\'s id');
const stopRecCallsAfterManualStop = stopRecCalls;
const beepsAfterManualStop = beepFreqs.length;
first.cb();   // firing the stale callback anyway must not double-stop
if(stopRecCalls !== stopRecCallsAfterManualStop) throw new Error('the stale cap callback called stopRec again');
if(beepFreqs.length !== beepsAfterManualStop) throw new Error('the stale cap callback played another cue');
"#,
    ));
}

// if the capture already ended some other way before the cap fires -- a
// dropped mic, a race, anything not routed through the button's own stop
// path -- firing the cap must be a pure no-op: no extra stopRec, no extra
// beep.
#[test]
fn car_new_cap_firing_after_the_recording_already_ended_is_a_no_op() {
    run(wrap(
        &car_new_setup(),
        r#"
await $('#carNew').onclick();
const beepsBeforeCap = beepFreqs.length;
rec = null;   // the capture ended some other way, outside the button's own stop path
timers[0].cb();
if(stopRecCalls !== 0) throw new Error('the cap called stopRec on a capture that had already ended, stopRecCalls=' + stopRecCalls);
if(beepFreqs.length !== beepsBeforeCap) throw new Error('the cap played a cue for a capture that had already ended');
"#,
    ));
}

// a refused mic on #carNew must not arm the spawn flow: no cue, no timer
// registered, the button must not render as recording, and -- because
// `carSpawn` was never set to non-null -- a later dictated capture (a prompt
// answer) falls through to carSend (POSTs /api/send) rather than being
// hijacked into the spawn flow.
#[test]
fn car_new_with_a_refused_microphone_does_not_arm_the_spawn_flow() {
    let setup = format!(
        "{}\nfunction startRec(){{ startRecCalls++; }}\n{}\n{}\n{}\n{}\n",
        dom_stub(),
        location_js("?car=1"),
        storage_js(None),
        timer_stub_js(),
        r#"
const fetchCalls = [];
const fetch = async (url, opts) => {
  fetchCalls.push({url, opts});
  if(url === '/api/send') return { ok: true, status: 200, json: async () => ({}) };
  throw new Error('unexpected fetch: ' + url);
};
"#
    );
    run(wrap(
        &setup,
        r#"
await $('#carNew').onclick();
if(startRecCalls !== 1) throw new Error('tapping #carNew did not attempt to start a recording');
if(beepFreqs.length !== 0) throw new Error('a refused microphone must not cue "listening"');
if(timers.length !== 0) throw new Error('a refused microphone must not register a cap timer');
if($('#carNew').classList.contains('rec')) throw new Error('a refused microphone must not paint #carNew red');

sel = 'pane-1';
await carDictated('some words');
const sendCalls = fetchCalls.filter(c => c.url === '/api/send');
if(sendCalls.length !== 1)
  throw new Error('a dictation after a refused #carNew capture should reach /api/send (the carSend fallthrough), got ' + JSON.stringify(fetchCalls));
"#,
    ));
}

// stopping a #carNew capture via a #carTalk tap (they share the one
// recorder) must clear `carNewRec` too, not just the cap timer -- otherwise
// #carNew keeps rendering as recording for an unrelated later #carTalk
// capture. The stub's `stopRec` nulls `rec` synchronously (the shipped page's
// real `stopRec` only nulls it once the recorder's own async `onstop`
// fires), so a later capture is stood in for here by setting `rec` back to a
// truthy value by hand before the render -- exactly the state a real
// in-flight #carTalk capture would leave it in.
#[test]
fn stopping_a_car_new_capture_via_car_talk_clears_car_new_rec() {
    run(wrap(
        &car_new_setup(),
        r#"
await $('#carNew').onclick();
if(!$('#carNew').classList.contains('rec')) throw new Error('the button did not render into its recording state');
await $('#carTalk').onclick();
rec = {};   // a later, unrelated capture (e.g. #carTalk answering a prompt) in flight
busy = false;
carTalkRender();
if($('#carNew').classList.contains('rec')) throw new Error('#carNew is rendered as recording for a capture #carNew did not start');
if($('#carNew').textContent === 'recording') throw new Error('#carNew still says "recording" for a capture #carNew did not start');
"#,
    ));
}

// requirement 8: the shipped page carries the #carNew markup between #carTalk
// and #carLeave, and its CSS rules live in the car-mode CSS section.
#[test]
fn the_shipped_page_has_the_car_new_button_markup_and_css() {
    let page =
        String::from_utf8_lossy(ayeaye::assets::bytes("app.html").expect("the app is embedded"))
            .into_owned();

    assert!(
        page.contains(r#"<button id="carNew" type="button">new agent</button>"#),
        "the #carNew button markup is missing or worded differently"
    );

    let car_css_start = page
        .find("/* ---- car mode")
        .expect("a car mode CSS section exists");
    let car_css_end = page[car_css_start..]
        .find("</style>")
        .map(|at| car_css_start + at)
        .expect("the car CSS section ends before the stylesheet does");
    let car_css = &page[car_css_start..car_css_end];

    assert!(
        car_css.contains("#carNew{")
            && car_css.contains("#carNew.rec{")
            && car_css.contains("#carNew:disabled{"),
        "the #carNew CSS rules are missing from the car-mode CSS section: {car_css}"
    );
}
