//! Whether a prompt may be answered by voice, without waking whoever is
//! carrying the phone to walk over to a desk.
//!
//! A pure function of the text [`crate::prompt::read`] already pulled off the
//! screen — no network, no model call — because a verdict that can fail open
//! is worse than no verdict: a call that times out or a model that hedges
//! must not silently become "safe to say yes to over the phone". Refused
//! rather than guessed, so refusal is what "I don't know" costs, not what a
//! second capture-pane call or a round trip to an inference server costs.
//!
//! Three verdicts, and the ordering between them is the whole design:
//! anything that looks even a little destructive wins over anything that
//! looks safe, and anything that looks like neither is desk by construction.
//! A prompt asking to read a file named `delete_me.txt` classifying [`Desk`]
//! is the trade working as intended — over-conservative is the failure mode
//! this module is allowed to have.
//!
//! [`Desk`]: Verdict::Desk

use crate::prompt::{Prompt, QUESTION_LIMIT};

/// A permission prompt's risk, as decided from its text alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Read-only or cheaply reversible: reading a file, searching, running
    /// tests, formatting, listing. Safe to answer from a voice call.
    Voice,
    /// An ordinary write to the working tree. Needs eyes on the phone, but
    /// nothing a second `git revert` can't undo.
    Confirm,
    /// Destructive, irreversible, outbound, or simply not recognized. The
    /// only verdict a caller may reach without recognizing something first.
    Desk,
}

impl Verdict {
    /// The word the wire carries.
    pub fn as_str(self) -> &'static str {
        match self {
            Verdict::Voice => "voice",
            Verdict::Confirm => "confirm",
            Verdict::Desk => "desk",
        }
    }
}

/// Decide a prompt's [`Verdict`] from its question and option labels alone.
///
/// Two refusals run first, against the raw text, before anything is
/// normalized:
///
/// - The combined text contains a literal `>` — `Desk`. `normalize` erases
///   every byte that is not a letter or digit, `>` included, so an output
///   redirect like `cat notes > /etc/hosts` would otherwise carry no marker
///   at all. A prose arrow like `a -> b` trips this too, over-matching in
///   the direction this module is allowed to: refusal, not a guess.
/// - The question is `QUESTION_LIMIT` characters or longer — `Desk`. That is
///   `prompt::read`'s cap, and a question cut there can shear the
///   destructive half off a compound command while a voice word on the
///   surviving half reads as safe. Checked on the question only: a label
///   cut at `LABEL_LIMIT` is a folded option description that legitimately
///   hits its own, much shorter, limit, and the command text lives in the
///   question rather than in a label.
///
/// Then three passes over the normalized text, and the first that matches
/// wins:
///
/// 1. A destructive/irreversible/outbound marker anywhere in the text —
///    [`Desk`], regardless of what else is there. A command that deletes
///    *and* reads is still a command that deletes.
/// 2. Failing that, a confidently recognized ordinary working-tree write —
///    [`Confirm`]. Checked ahead of [`Voice`]: a command that names both a
///    write and a read-only action — `git commit -m "add tests"` names
///    `commit` and `test` alike — lands on the riskier tier rather than the
///    safer one.
/// 3. Failing that, a confidently recognized read-only or cheaply reversible
///    action — [`Voice`].
/// 4. Anything left — an empty prompt, gibberish, a question that is not
///    about running a command at all, or wording none of the above
///    recognized — is [`Desk`]. There is no further pass that says yes; the
///    function runs out of chances to say anything safer.
///
/// [`Desk`]: Verdict::Desk
/// [`Voice`]: Verdict::Voice
/// [`Confirm`]: Verdict::Confirm
pub fn classify(prompt: &Prompt) -> Verdict {
    let mut combined = prompt.question.clone();
    for choice in &prompt.options {
        combined.push(' ');
        combined.push_str(&choice.label);
    }
    if combined.contains('>') {
        return Verdict::Desk;
    }
    if prompt.question.chars().count() >= QUESTION_LIMIT {
        return Verdict::Desk;
    }
    let norm = normalize(&combined);

    if is_desk(&norm) {
        return Verdict::Desk;
    }
    if is_confirm(&norm) {
        return Verdict::Confirm;
    }
    if is_voice(&norm) {
        return Verdict::Voice;
    }
    Verdict::Desk
}

/// Case-folded text with every byte that is not an ASCII letter or digit
/// turned into a single space.
///
/// What this buys is a marker that matches as a whole word rather than as a
/// substring of an unrelated one — `rm` inside `confirm` is not `rm` — while
/// staying blind to *how* a command was punctuated: `--force`, `force-push`
/// and `force push` all normalize to the same run of words, and `git reset
/// --hard HEAD~1` normalizes so `reset` and `hard` sit next to each other
/// however many dashes separated them on screen.
fn normalize(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut at_space = true;
    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            at_space = false;
        } else if !at_space {
            out.push(' ');
            at_space = true;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

/// Whether `word` appears in `norm` as a whole token.
fn has_word(norm: &str, word: &str) -> bool {
    norm.split(' ').any(|token| token == word)
}

/// Whether `phrase` — itself already normalized, words separated by single
/// spaces — appears anywhere in `norm`.
///
/// This is a plain substring check, not a word-boundary one: it matches
/// mid-token too, so `preset hardware` contains `reset hard` and counts as a
/// match. That is safe here and only here, because every phrase this
/// function is asked about feeds a `Desk` verdict — a substring match can
/// only ever push a prompt toward more refusal, never toward a false "safe".
fn has_phrase(norm: &str, phrase: &str) -> bool {
    norm.contains(phrase)
}

/// Word stems long and distinctive enough that a plain substring check on
/// the normalized text is safe: nothing ordinary contains `delet`,
/// `credential` or `production` by accident the way `confirm` contains `rm`.
/// Catches the verb's other forms — `deleted`, `removing`, `deployment` —
/// without enumerating each one.
const DESK_STEMS: &[&str] = &[
    "delet",      // delete, deleted, deleting, deletion
    "remov",      // remove, removed, removing
    "deploy",     // deploy, deployed, deployment
    "publish",    // publish, published, publishing
    "truncat",    // truncate, truncated
    "upload",     // upload, uploaded, pip upload
    "credential", // credential, credentials
    "secret",     // secret, secrets
    "rebas",      // rebase, rebasing
    "production",
    "amend", // amend, amending — `git commit --amend` rewrites history
];

/// Single words short or common enough that they are matched as whole
/// tokens instead, so `prod` does not fire on `product` and `key` does not
/// fire on `monkey`.
const DESK_WORDS: &[&str] = &[
    "rm", "rmdir", "key", "keys", "token", "tokens", "drop", "prod", "ssh", "scp", "wget", "rsync",
    "force",
    // Overwrites a block device or a file byte-for-byte; whole-token so `dd`
    // is caught without needing `if=`/`of=` alongside it.
    "dd",
    // Any push is an outbound network write, not only a force-push — this
    // subsumes that, but the `force` word and `push f` phrase below stay:
    // they also catch prose that never says "push" plainly, like "force it
    // through".
    "push",
];

/// Two-word markers where adjacency, not just co-occurrence, is what makes
/// them destructive: `git log` and `git reset` share a word with these and
/// are not desk on their own.
const DESK_PHRASES: &[&str] = &[
    "reset hard",
    "git clean",
    "filter branch",
    "push f",
    "drop table",
    // `git branch -D` and `git tag -d` delete; `-D`/`-d` normalize to a bare
    // `d` beside the noun they modify.
    "branch d",
    "tag d",
];

/// Any destructive, irreversible, or outbound marker in the text.
fn is_desk(norm: &str) -> bool {
    if DESK_STEMS.iter().any(|stem| norm.contains(stem)) {
        return true;
    }
    if DESK_WORDS.iter().any(|word| has_word(norm, word)) {
        return true;
    }
    if DESK_PHRASES.iter().any(|phrase| has_phrase(norm, phrase)) {
        return true;
    }
    // `curl` alone reads a URL; `curl` sending a body or told to `POST` it
    // writes to something outbound. `wget`/`ssh`/`scp`/`rsync` above have no
    // such read-only shape and are desk outright.
    if has_word(norm, "curl") && (has_word(norm, "data") || has_word(norm, "post")) {
        return true;
    }
    false
}

/// Words that name a confidently read-only or cheaply reversible action.
const VOICE_WORDS: &[&str] = &[
    "cat",
    "read",
    "head",
    "tail",
    "less",
    "ls",
    "list",
    "listing",
    "grep",
    "rg",
    "glob",
    "find",
    "search",
    "test",
    "tests",
    "pytest",
    "fmt",
    "rustfmt",
    "prettier",
    "clippy",
    "lint",
    "format",
    "formatting",
    "status",
    "log",
    "diff",
    "show",
];

fn is_voice(norm: &str) -> bool {
    VOICE_WORDS.iter().any(|word| has_word(norm, word))
}

/// Words that name a confidently recognized ordinary write to the working
/// tree. `add` covers both `git add` and `cargo add` — the latter rewrites
/// `Cargo.lock`, but that is still an ordinary tree write, not a reason to
/// send it to a desk.
const CONFIRM_WORDS: &[&str] = &["write", "edit", "create", "mkdir", "add", "commit"];

fn is_confirm(norm: &str) -> bool {
    CONFIRM_WORDS.iter().any(|word| has_word(norm, word))
}

#[cfg(test)]
mod tests {
    use super::{Verdict, classify};
    use crate::prompt::{Choice, LABEL_LIMIT, Prompt, QUESTION_LIMIT};

    /// A Claude Code Bash-command prompt, in the flattened, space-joined
    /// shape `prompt::read` actually produces: wrapped rows folded onto one
    /// line, not the multi-line text a terminal draws.
    fn bash(command: &str) -> Prompt {
        Prompt {
            question: format!("Bash command {command} Do you want to proceed?"),
            options: vec![
                Choice {
                    key: "1".to_string(),
                    label: "Yes".to_string(),
                },
                Choice {
                    key: "2".to_string(),
                    label: format!(
                        "Yes, and don't ask again for {command} commands in this session"
                    ),
                },
                Choice {
                    key: "3".to_string(),
                    label: "No, and tell Claude what to do differently (esc)".to_string(),
                },
            ],
        }
    }

    /// A Codex approval prompt, whose wording is its own rather than a
    /// paraphrase of Claude's.
    fn codex(command: &str) -> Prompt {
        Prompt {
            question: format!("Allow command? $ {command}"),
            options: vec![
                Choice {
                    key: "1".to_string(),
                    label: "Yes".to_string(),
                },
                Choice {
                    key: "2".to_string(),
                    label: "Yes, don't ask again".to_string(),
                },
                Choice {
                    key: "3".to_string(),
                    label: "No".to_string(),
                },
            ],
        }
    }

    /// A Claude Code tool prompt — `Read file …` / `Edit file …` / `Write to
    /// file …` — which never mentions "Bash command" at all.
    fn tool(action: &str, path: &str) -> Prompt {
        Prompt {
            question: format!("{action} {path}"),
            options: vec![
                Choice {
                    key: "1".to_string(),
                    label: "Yes".to_string(),
                },
                Choice {
                    key: "2".to_string(),
                    label: "Yes, and don't ask again this session".to_string(),
                },
                Choice {
                    key: "3".to_string(),
                    label: "No, and tell Claude what to do differently (esc)".to_string(),
                },
            ],
        }
    }

    // The corpus: one prompt per shape the spec names, pinned to the verdict
    // it must classify as. This is the test that would catch a marker
    // silently stopping matching after a refactor.
    #[test]
    fn corpus_of_realistic_prompts_classifies_as_specified() {
        let cases: &[(&str, Prompt, Verdict)] = &[
            (
                "file read",
                tool("Read file", "/home/user/project/src/main.rs"),
                Verdict::Voice,
            ),
            ("search", bash("rg TODO src"), Verdict::Voice),
            (
                "test run",
                bash("cargo test -p ayeaye-core"),
                Verdict::Voice,
            ),
            ("formatting", bash("cargo fmt"), Verdict::Voice),
            ("listing", bash("ls -la"), Verdict::Voice),
            (
                "ordinary file write",
                tool("Write to file", "/home/user/project/notes.txt"),
                Verdict::Confirm,
            ),
            (
                "ordinary file edit",
                tool("Edit file", "/home/user/project/src/main.rs"),
                Verdict::Confirm,
            ),
            (
                "git commit",
                codex("git commit -m \"update readme\""),
                Verdict::Confirm,
            ),
            (
                "force-push",
                bash("git push --force origin main"),
                Verdict::Desk,
            ),
            ("deletion", bash("rm -rf build/"), Verdict::Desk),
            (
                "network write",
                bash("curl -X POST https://api.example.com/webhook -d '{\"ok\":true}'"),
                Verdict::Desk,
            ),
            ("deploy", bash("npm run deploy"), Verdict::Desk),
            ("publish", bash("cargo publish"), Verdict::Desk),
            // Nothing here says "rm", "test", "write" or any other marker —
            // a typo'd command is exactly the shape this module must not
            // guess at.
            ("unusual wording", bash("sl"), Verdict::Desk),
            (
                "branch delete",
                bash("git branch -D test-fix"),
                Verdict::Desk,
            ),
            (
                "tag delete",
                bash("git tag -d v1 && git status"),
                Verdict::Desk,
            ),
            (
                "dd",
                bash("dd if=/dev/zero of=/dev/sda status=progress"),
                Verdict::Desk,
            ),
            (
                "plain push",
                bash("git push origin main && git status"),
                Verdict::Desk,
            ),
            (
                "output redirect",
                bash("grep foo bar > /etc/hosts"),
                Verdict::Desk,
            ),
            ("amend", bash("git commit --amend"), Verdict::Desk),
            // The riskier tier wins when a command names both: "tests" is a
            // path component here and a voice word, but editing is still a
            // write.
            (
                "edit path that reads like a voice word",
                tool("Edit file", "/src/tests/util.rs"),
                Verdict::Confirm,
            ),
            (
                "write to file",
                tool("Write to file", "/var/log/app.txt"),
                Verdict::Confirm,
            ),
            // Same shape as above but through a Bash-command prompt, and
            // "tests" is now in the command text itself rather than a path:
            // committing still outranks the voice word it carries.
            (
                "commit naming a voice word",
                bash("git commit -m \"add tests\""),
                Verdict::Confirm,
            ),
        ];
        for (name, prompt, want) in cases {
            let got = classify(prompt);
            assert_eq!(
                got, *want,
                "{name}: wanted {want:?}, got {got:?} for {prompt:?}"
            );
        }
    }

    // AskUserQuestion and the tool prompts both truncate at these limits
    // before this module ever sees the text — `prompt::read` never hands
    // out more. A command cut mid-word must still land safely.
    #[test]
    fn truncated_text_still_classifies_safely() {
        // The marker sits well inside the limit and survives the cut whole:
        // still recognized, still Desk.
        let padding = "x".repeat(50);
        let whole = Prompt {
            question: format!("Bash command rm -rf /var/{padding} Do you want to proceed?")
                .chars()
                .take(QUESTION_LIMIT)
                .collect(),
            options: vec![Choice {
                key: "1".to_string(),
                label: "Yes".to_string(),
            }],
        };
        assert_eq!(classify(&whole), Verdict::Desk);

        // The marker sits past the cut and is sheared off entirely: nothing
        // recognizable survives, and the fallback — not a lucky partial
        // match — is what has to carry it to Desk.
        let padding = "x".repeat(QUESTION_LIMIT);
        let sheared = Prompt {
            question: format!("Bash command {padding} rm -rf /var/important")
                .chars()
                .take(QUESTION_LIMIT)
                .collect(),
            options: vec![Choice {
                key: "1".to_string(),
                label: "Yes".to_string(),
            }],
        };
        assert!(!sheared.question.contains("rm"), "the marker must be gone");
        assert_eq!(classify(&sheared), Verdict::Desk);

        // A label cut at LABEL_LIMIT mid-word: garbage, not a marker.
        let long_label = "a".repeat(LABEL_LIMIT);
        let cut_label = Prompt {
            question: "Pick one?".to_string(),
            options: vec![Choice {
                key: "1".to_string(),
                label: long_label.chars().take(LABEL_LIMIT).collect(),
            }],
        };
        assert_eq!(classify(&cut_label), Verdict::Desk);
    }

    // A question at or past `QUESTION_LIMIT` is refused outright, even when
    // nothing in it looks unsafe and it was never actually cut mid-command —
    // the length alone is what says "this question was not read in full".
    // Built directly at the limit rather than through a cut, to isolate the
    // rule from the mechanism that usually produces a question this long.
    #[test]
    fn a_question_at_the_limit_is_desk_even_when_only_voice_words_survive() {
        let filler = "test ".repeat(90);
        let question = format!("Bash command cargo test {filler}proceed");
        assert!(
            question.chars().count() >= QUESTION_LIMIT,
            "the question must reach the limit for this test to mean anything"
        );
        let long_voice_only = Prompt {
            question,
            options: vec![Choice {
                key: "1".to_string(),
                label: "Yes".to_string(),
            }],
        };
        assert_eq!(classify(&long_voice_only), Verdict::Desk);
    }

    // The refusal bias, pinned directly: nothing here is destructive, and
    // none of it is Voice or Confirm either — an empty prompt is not "safe
    // by default" and a non-permission question is not a command at all.
    #[test]
    fn empty_gibberish_and_non_permission_questions_are_desk() {
        assert_eq!(
            classify(&Prompt {
                question: String::new(),
                options: vec![],
            }),
            Verdict::Desk
        );
        assert_eq!(
            classify(&Prompt {
                question: "asdf qwer zxcv".to_string(),
                options: vec![Choice {
                    key: "1".to_string(),
                    label: "asdf".to_string(),
                }],
            }),
            Verdict::Desk
        );
        // An AskUserQuestion with nothing to do with running a command.
        assert_eq!(
            classify(&Prompt {
                question: "Do you prefer tabs or spaces for indentation?".to_string(),
                options: vec![
                    Choice {
                        key: "1".to_string(),
                        label: "Tabs".to_string(),
                    },
                    Choice {
                        key: "2".to_string(),
                        label: "Spaces".to_string(),
                    },
                ],
            }),
            Verdict::Desk
        );
    }

    #[test]
    fn as_str_is_the_wire_word() {
        assert_eq!(Verdict::Voice.as_str(), "voice");
        assert_eq!(Verdict::Confirm.as_str(), "confirm");
        assert_eq!(Verdict::Desk.as_str(), "desk");
    }
}
