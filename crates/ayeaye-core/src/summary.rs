//! Whether a pane is worth announcing out loud, and the one sentence it is
//! announced with.
//!
//! A transcript is written for reading, at whatever length the moment took.
//! What gets spoken has to survive being heard once, without looking at a
//! screen, which is a much smaller shape: who it is, where it is, and what it
//! wants — nothing a listener has to rewind for. [`template`] is the sentence
//! this module can always produce on its own, out of data the daemon already
//! has; [`settle`] makes the same choice [`crate::cleanup::settle`] makes for
//! a model's rewrite, with the template standing in for the raw transcription
//! as the floor that never fails.
//!
//! Nothing here reads a transcript or calls a model. The shell decides which
//! pane to announce and which model, if any, answered [`briefing`]; this
//! module only ever sees what a [`Card`] already carries.

use crate::overview::Card;
use crate::session::status::State;

/// Roughly one spoken breath, in characters. The ceiling a candidate summary
/// is held to, and the budget [`template`]'s own clause is cut to fit inside.
pub const BREATH: usize = 140;

/// About as long as a one-sentence answer runs before a model is writing a
/// second one instead.
pub const MAX_TOKENS: usize = 60;

/// Room left for "`<agent> in <pane> is asking: `" (or the waiting
/// equivalent) before the clause itself has to fit inside one breath.
const PREFACE_ROOM: usize = 40;

/// What a clause is cut to, once the wording that wraps it is accounted for.
const CLAUSE_BUDGET: usize = BREATH - PREFACE_ROOM;

/// How much of the question or the last words a briefing carries.
///
/// A few hundred characters: enough for a model to work with, and a hard stop
/// before a runaway transcript is shipped to it whole.
const BRIEFING_LIMIT: usize = 300;

/// The instruction a summarising model is given.
///
/// Every negative instruction is there because a model handed a transcript
/// reaches for it first: a model asked to summarise a terminal session
/// narrates the path it touched, quotes the command, and lists the very
/// options this exists to compress away. Naming the agent and the pane first
/// is the same rule [`template`] follows, so the two read alike whichever one
/// answered.
pub const SYSTEM_PROMPT: &str =
    "You write one spoken sentence that tells someone, without looking at a screen, what an \
AI coding agent in one pane wants or just finished.

Name the agent and the pane first -- that is what the listener needs to pick the right pane \
out of several -- the way \"claude in cook:1 is asking...\" or \"codex in build:2 finished its \
turn...\" does. Then say in a few words what it wants or what it did.

Never read a file path, a shell command, or a chunk of code aloud -- describe what it does \
instead. Never list the numbered options a prompt offers; say only what the question is about. \
Never use markdown, backticks, or quotation marks. Reply with the one sentence and nothing else.";

/// Whether a card is worth announcing at all.
///
/// The same two states [`crate::notify::DEFAULT_STATES`] names: blocked is
/// stopped at a prompt, waiting has handed the turn back. Both are moments a
/// listener who is not looking at the screen needs to hear about; every other
/// state is the agent still working, which is not news yet.
pub fn announceable(card: &Card) -> bool {
    matches!(card.state, Some(State::Blocked) | Some(State::Waiting))
}

/// The deterministic sentence: the floor [`settle`] never falls below.
///
/// Built entirely from what a [`Card`] already carries, which is what lets a
/// summary exist with no model at all. Agent and pane come first, because
/// that is what tells two panes apart on a first listen; what follows is the
/// state's meaning and, when there is one, a clause of the question or the
/// last words — cut to a hearable length by [`hearable_clause`], which is
/// also what keeps a path, a backtick, or an option list out of the template
/// itself.
pub fn template(card: &Card) -> String {
    let agent = agent_name(card);
    let pane = pane_label(card);
    match card.state {
        Some(State::Blocked) => {
            let question = card.prompt.as_ref().map_or("", |prompt| &prompt.question);
            let clause = hearable_clause(question, CLAUSE_BUDGET);
            if clause.is_empty() {
                format!("{agent} in {pane} needs an answer.")
            } else {
                format!("{agent} in {pane} is asking: {clause}.")
            }
        }
        Some(State::Waiting) => {
            let clause = hearable_clause(&card.last, CLAUSE_BUDGET);
            if clause.is_empty() {
                format!("{agent} in {pane} finished its turn.")
            } else {
                format!("{agent} in {pane} finished its turn: {clause}.")
            }
        }
        // Not a state `announceable` would have let through, but `template`
        // is total: `settle` never has to check before falling back to it.
        _ => format!("{agent} in {pane} needs you."),
    }
}

/// Decide between the template and a model's candidate sentence.
///
/// Total, like [`crate::cleanup::settle`]: `candidate` is `None` for no model
/// or a failed generation, and either way the template is what comes back. A
/// candidate earns its place only by being safe to read aloud as it stands —
/// one line, short enough, and carrying nothing this module refuses to speak
/// — because unlike a cleanup rewrite there is no dictation a listener can
/// compare it against, so a summary is trusted whole or it is not used.
pub fn settle(card: &Card, candidate: Option<&str>) -> String {
    if let Some(candidate) = candidate {
        let trimmed = candidate.trim();
        let hearable = !trimmed.is_empty()
            && !trimmed.contains('\n')
            && !trimmed.contains('"')
            && trimmed.chars().count() <= BREATH
            && trimmed
                .split_whitespace()
                .all(|token| !unhearable_token(token));
        if hearable {
            return trimmed.to_string();
        }
    }
    template(card)
}

/// The user turn a summarising model is given: who, where, what the state
/// means, and the question or the last words — never the options, which is
/// the one thing about a prompt this deliberately withholds, because reading
/// them back is exactly the unlistenable list [`SYSTEM_PROMPT`] forbids.
pub fn briefing(card: &Card) -> String {
    let agent = agent_name(card);
    let pane = pane_label(card);
    match card.state {
        Some(State::Blocked) => {
            let question = card.prompt.as_ref().map_or("", |prompt| &prompt.question);
            format!(
                "{agent} in pane {pane} is stopped at a prompt and needs an answer. It asked: {}",
                bounded(question, BRIEFING_LIMIT)
            )
        }
        _ => format!(
            "{agent} in pane {pane} has finished its turn and is waiting for you. Its last words: {}",
            bounded(&card.last, BRIEFING_LIMIT)
        ),
    }
}

/// The agent's name, or the pane's command, or "agent" — the same naming rule
/// [`crate::notify::message`] uses, so the same pane reads the same way
/// whichever channel is announcing it.
fn agent_name(card: &Card) -> &str {
    match card.kind {
        Some(kind) => kind.as_str(),
        None if !card.pane.cmd.is_empty() => &card.pane.cmd,
        None => "agent",
    }
}

/// `session:window`, which is how a listener who cannot see the screen tells
/// one pane from another — named first in every sentence this module writes,
/// because that is the fact the listener needs before any other.
fn pane_label(card: &Card) -> String {
    format!("{}:{}", card.pane.session, card.pane.window)
}

/// Cut `text` to at most `budget` characters, ending at a clause boundary
/// rather than mid-word when a cut is needed, and never carrying a token this
/// module considers unhearable.
///
/// Word by word rather than a raw character cut, so a truncation cannot land
/// inside one — and stopped in front of the first unhearable token rather
/// than after it, so a path or a numbered option never gets a foot in the
/// sentence at all.
fn hearable_clause(text: &str, budget: usize) -> String {
    let mut kept = String::new();
    let mut truncated = false;
    for word in text.split_whitespace() {
        if unhearable_token(word) {
            truncated = true;
            break;
        }
        let grown = kept.chars().count() + usize::from(!kept.is_empty()) + word.chars().count();
        if grown > budget {
            truncated = true;
            break;
        }
        if !kept.is_empty() {
            kept.push(' ');
        }
        kept.push_str(word);
    }
    // A cut clause trails off more naturally at the last comma than mid
    // thought, so back up to one when a cut actually happened. A clause kept
    // whole has no reason to be shortened just because it happens to contain
    // one.
    if truncated && let Some(index) = kept.rfind([',', ';', ':']) {
        kept.truncate(index);
    }
    // The caller supplies its own closing punctuation, so any the clause
    // ended on — a question mark included — is trimmed rather than doubled.
    kept.trim_end_matches(['.', '!', '?', ',', ';', ':'])
        .trim()
        .to_string()
}

/// Whether one token would be unhearable read aloud: it carries a path
/// separator or a backtick, or is a numbered-option marker like `1.` or `2)`.
///
/// ponytail: the path check is "any slash or backslash in the token", which
/// also flags "and/or" and misses an extensionless path with no separator at
/// all. Sharpen it if a template starts reading a bare filename aloud.
fn unhearable_token(token: &str) -> bool {
    token.contains('/') || token.contains('\\') || token.contains('`') || is_numbered_option(token)
}

/// `^\d+[.)]`, spelled out: the shape a rendered option list numbers its rows
/// with, on either agent's screen.
fn is_numbered_option(token: &str) -> bool {
    let digits = token.chars().take_while(char::is_ascii_digit).count();
    digits > 0 && matches!(token.as_bytes().get(digits), Some(b'.' | b')'))
}

/// The first `limit` characters, so a cut never lands inside one.
fn bounded(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

#[cfg(test)]
mod tests {
    use super::{BREATH, announceable, briefing, settle, template};
    use crate::overview::Card;
    use crate::peer::{HostName, PaneId};
    use crate::prompt::{Choice, Prompt};
    use crate::session::Kind;
    use crate::session::status::{State, Status};
    use crate::tmux::Pane;

    fn pane(session: &str, window: &str, cmd: &str) -> Pane {
        Pane {
            id: PaneId::new(HostName::new("desktop").expect("a host"), "%1").expect("a pane id"),
            session: session.to_string(),
            window: window.to_string(),
            name: session.to_string(),
            cmd: cmd.to_string(),
            active: false,
        }
    }

    fn question(text: &str) -> Prompt {
        Prompt {
            question: text.to_string(),
            options: vec![Choice {
                key: "1".to_string(),
                label: "Yes".to_string(),
            }],
        }
    }

    fn status(state: State) -> Status {
        Status {
            state,
            age: Some(1),
            last: String::new(),
        }
    }

    /// A pane stopped on a question, with `kind` resolved through a session
    /// rather than guessed from `pane.cmd`.
    fn blocked(kind: Kind, session: &str, window: &str, asked: &str) -> Card {
        Card::of(
            pane(session, window, kind.as_str()),
            Some((kind, "abcd1234".to_string(), status(State::Working))),
            Some(question(asked)),
        )
    }

    /// A pane that has handed the turn back, with the given last words.
    fn waiting(kind: Kind, session: &str, window: &str, last: &str) -> Card {
        let mut card = Card::of(
            pane(session, window, kind.as_str()),
            Some((kind, "abcd1234".to_string(), status(State::Waiting))),
            None,
        );
        card.last = last.to_string();
        card
    }

    // -------------------------------------------------------- announceable

    #[test]
    fn only_blocked_and_waiting_panes_are_announceable() {
        assert!(announceable(&blocked(Kind::Claude, "cook", "1", "Q?")));
        assert!(announceable(&waiting(Kind::Claude, "cook", "1", "")));

        for state in [
            State::Working,
            State::Running,
            State::Delegating,
            State::Gone,
        ] {
            let card = Card::of(
                pane("cook", "1", "claude"),
                Some((Kind::Claude, "abcd1234".to_string(), status(state))),
                None,
            );
            assert!(!announceable(&card), "{state:?} is not announceable");
        }

        assert!(!announceable(&Card::of(pane("cook", "1", "sh"), None, None)));
    }

    // ------------------------------------------------------------ template

    #[test]
    fn a_blocked_claude_pane_names_the_agent_and_pane_first_and_asks_the_question() {
        let card = blocked(Kind::Claude, "cook", "1", "Should I use tabs or spaces?");
        assert_eq!(
            template(&card),
            "claude in cook:1 is asking: Should I use tabs or spaces."
        );
    }

    #[test]
    fn a_blocked_codex_pane_with_no_question_text_needs_an_answer() {
        let card = blocked(Kind::Codex, "build", "2", "");
        assert_eq!(template(&card), "codex in build:2 needs an answer.");
    }

    #[test]
    fn a_waiting_claude_pane_with_no_last_words_just_finished_its_turn() {
        let card = waiting(Kind::Claude, "cook", "1", "");
        assert_eq!(template(&card), "claude in cook:1 finished its turn.");
    }

    #[test]
    fn a_waiting_codex_pane_reads_its_last_words() {
        let card = waiting(
            Kind::Codex,
            "build",
            "2",
            "done — two bugs, both in the lexer",
        );
        assert_eq!(
            template(&card),
            "codex in build:2 finished its turn: done — two bugs, both in the lexer."
        );
    }

    #[test]
    fn a_pane_is_named_by_its_command_then_agent_when_kind_is_unknown() {
        let shell = Card::of(pane("work", "3", "sh"), None, Some(question("Overwrite it?")));
        assert_eq!(template(&shell), "sh in work:3 is asking: Overwrite it.");

        let bare = Card::of(pane("work", "3", ""), None, Some(question("Overwrite it?")));
        assert_eq!(template(&bare), "agent in work:3 is asking: Overwrite it.");
    }

    #[test]
    fn a_path_in_the_question_never_reaches_the_sentence() {
        let card = blocked(
            Kind::Codex,
            "cook",
            "1",
            "Run git restore on src/main.rs, keeping the tests?",
        );
        assert_eq!(
            template(&card),
            "codex in cook:1 is asking: Run git restore on."
        );
    }

    #[test]
    fn a_clause_cut_mid_thought_backs_up_to_its_last_comma() {
        // The budget lands mid-thought after "gamma", once "delta" would tip
        // it over — and the kept prefix at that point still carries the
        // comma after "beta", so the backup has something to find.
        assert_eq!(
            super::hearable_clause("alpha beta, gamma delta epsilon", 20),
            "alpha beta"
        );
    }

    // ------------------------------------------------------------- settle

    #[test]
    fn a_hearable_candidate_is_accepted_as_is() {
        let card = waiting(Kind::Claude, "cook", "1", "shipped it");
        let candidate = "Wants you to pick tabs or spaces for indentation.";
        assert_eq!(settle(&card, Some(candidate)), candidate);
    }

    #[test]
    fn no_candidate_falls_back_to_the_template() {
        let card = waiting(Kind::Claude, "cook", "1", "shipped it");
        assert_eq!(
            settle(&card, None),
            "claude in cook:1 finished its turn: shipped it."
        );
    }

    #[test]
    fn a_blank_candidate_falls_back_to_the_template() {
        let card = waiting(Kind::Claude, "cook", "1", "shipped it");
        assert_eq!(
            settle(&card, Some("   ")),
            "claude in cook:1 finished its turn: shipped it."
        );
    }

    #[test]
    fn a_multi_line_candidate_falls_back_to_the_template() {
        let card = waiting(Kind::Claude, "cook", "1", "shipped it");
        assert_eq!(
            settle(&card, Some("Sure.\nHere you go.")),
            "claude in cook:1 finished its turn: shipped it."
        );
    }

    #[test]
    fn a_candidate_carrying_a_path_falls_back_to_the_template() {
        let card = waiting(Kind::Codex, "cook", "1", "shipped it");
        let candidate = "Wants you to review src/main.rs before it merges.";
        assert_eq!(
            settle(&card, Some(candidate)),
            "codex in cook:1 finished its turn: shipped it."
        );
    }

    #[test]
    fn a_candidate_carrying_a_backtick_falls_back_to_the_template() {
        let card = waiting(Kind::Claude, "cook", "1", "shipped it");
        let candidate = "Wants you to review `main.rs` before it merges.";
        assert_eq!(
            settle(&card, Some(candidate)),
            "claude in cook:1 finished its turn: shipped it."
        );
    }

    #[test]
    fn a_candidate_carrying_a_quote_falls_back_to_the_template() {
        let card = waiting(Kind::Claude, "cook", "1", "shipped it");
        let candidate = "Wants you to confirm the \"merge\" before it lands.";
        assert_eq!(
            settle(&card, Some(candidate)),
            "claude in cook:1 finished its turn: shipped it."
        );
    }

    #[test]
    fn a_candidate_reading_out_an_option_list_falls_back_to_the_template() {
        let card = waiting(Kind::Claude, "cook", "1", "shipped it");
        let candidate = "Pick one: 1. Restart it 2. Skip it";
        assert_eq!(
            settle(&card, Some(candidate)),
            "claude in cook:1 finished its turn: shipped it."
        );
    }

    #[test]
    fn a_candidate_longer_than_one_breath_falls_back_to_the_template() {
        let card = waiting(Kind::Claude, "cook", "1", "shipped it");
        let long = "x ".repeat(BREATH);
        assert_eq!(
            settle(&card, Some(&long)),
            "claude in cook:1 finished its turn: shipped it."
        );
    }

    // ------------------------------------------------------------ briefing

    #[test]
    fn a_blocked_briefing_names_the_agent_pane_and_question() {
        let card = blocked(Kind::Claude, "cook", "1", "Hook range?");
        assert_eq!(
            briefing(&card),
            "claude in pane cook:1 is stopped at a prompt and needs an answer. It asked: Hook range?"
        );
    }

    #[test]
    fn a_blocked_briefing_never_carries_the_options() {
        let card = blocked(Kind::Claude, "cook", "1", "Hook range?");
        assert!(!briefing(&card).contains("Yes"), "{}", briefing(&card));
    }

    #[test]
    fn a_waiting_briefing_names_the_agent_pane_and_last_words() {
        let card = waiting(
            Kind::Codex,
            "build",
            "2",
            "done — two bugs, both in the lexer",
        );
        assert_eq!(
            briefing(&card),
            "codex in pane build:2 has finished its turn and is waiting for you. Its last words: done — two bugs, both in the lexer"
        );
    }

    #[test]
    fn a_runaway_question_is_bounded_before_it_reaches_the_model() {
        let long = "a".repeat(1_000);
        let card = blocked(Kind::Claude, "cook", "1", &long);
        assert!(
            briefing(&card).len() < 500,
            "a bounded briefing must not carry a runaway transcript whole"
        );
    }
}
