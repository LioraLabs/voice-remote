//! Did what was set up actually work?
//!
//! The health report is the last thing setup does before
//! it tells somebody they are finished. Every check here is a pure function from
//! *evidence* to a [`Verdict`]: an HTTP status, a command's exit status, a name
//! on `PATH`. Making the request is the shell's; deciding what it means is this.
//!
//! # Four marks, not three
//!
//! The ticket asks for three outcomes — passed, failed, and could-not-run — and
//! this delivers four, because the shell has four and a port is never less
//! honest than what it replaces:
//!
//! ```text
//!   ok        it was checked and it works
//!   FAILED    it was checked and it does not
//!   skipped   it is not part of what you asked for, so there was nothing to check
//!   unknown   it is part of what you asked for and setup could not tell
//! ```
//!
//! They are never collapsed into fewer. A check that was skipped because nobody
//! asked for it and a check that passed are different facts, and a closing
//! screen that renders them the same way is how somebody ends up believing their
//! phone can reach their agents when nothing was ever set up. `unknown` is the
//! fourth because "setup has no curl" is not a passing grade either, and calling
//! it one would be the worst answer available.
//!
//! # The one assertion
//!
//! Every check here measures something except one, which *asserts*: a request
//! carrying no key must be refused. A 200 there means anybody who can reach the
//! address can drive the coding agents on this computer, and it is the single
//! verdict in the whole step that fails it outright rather than leaving it
//! unfinished.

/// What became of one check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Checked, and it works.
    Passed,
    /// Checked, and it does not.
    Failed,
    /// Not part of what was asked for, so there was nothing to check.
    Skipped,
    /// Part of what was asked for, and setup could not tell.
    Unknown,
}

impl Verdict {
    /// The mark that goes in front of the line, as the shell prints it.
    pub fn mark(self) -> &'static str {
        match self {
            Verdict::Passed => "ok",
            Verdict::Failed => "FAILED",
            Verdict::Skipped => "skipped",
            Verdict::Unknown => "unknown",
        }
    }

    /// The trailing half-sentence that makes a mark mean something on its own.
    ///
    /// Two of the four say nothing: "ok" and "FAILED" are complete. The other
    /// two are the ones that get mistaken for each other, so neither is ever
    /// printed bare.
    pub fn because(self) -> Option<&'static str> {
        match self {
            Verdict::Passed | Verdict::Failed => None,
            Verdict::Skipped => Some("you did not ask for this"),
            Verdict::Unknown => Some("setup could not check this"),
        }
    }
}

/// One check, its verdict, and what it was about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    /// The short name it is remembered under.
    pub name: &'static str,
    /// What was being checked, in words somebody reads once.
    pub claim: String,
    /// What became of it.
    pub verdict: Verdict,
    /// The evidence, for whoever has to fix it. Never shown as the verdict.
    pub detail: Option<String>,
    /// Whether the claim already says why this verdict is what it is.
    ///
    /// The default qualification for `skipped` is "you did not ask for this",
    /// and it is right for every check that reports on something a person
    /// chooses. It is *wrong* for the ones that report a fact about the machine:
    /// "this tiering does not size AMD cards — you did not ask for this" tells
    /// somebody they declined a thing they never had the option of. So a check
    /// whose own claim carries the reason says so, and keeps the mark without
    /// the sentence.
    pub explains_itself: bool,
}

impl Check {
    /// One line: the mark, the claim, and the qualification a mark needs.
    pub fn line(&self) -> String {
        match self.verdict.because().filter(|_| !self.explains_itself) {
            Some(because) => format!("{:>7}  {} — {because}", self.verdict.mark(), self.claim),
            None => format!("{:>7}  {}", self.verdict.mark(), self.claim),
        }
    }
}

/// How the whole step came out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Everything asked for was checked and works.
    Done,
    /// Something did not work, or could not be checked. Not a reason to stop:
    /// the shell answers PENDING here, and a pending step never fails a run.
    Unfinished,
    /// The lock is off. The one outcome that fails outright, and the reason this
    /// step is not optional.
    Insecure,
}

/// Everything that was checked, and what it came to.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Report {
    /// In the order they were checked.
    pub checks: Vec<Check>,
    /// Whether an unauthenticated request was answered in full.
    pub insecure: bool,
}

impl Report {
    /// Record one check.
    pub fn record(&mut self, check: Check) {
        self.checks.push(check);
    }

    /// Record the one check that can fail the whole step, from its evidence.
    ///
    /// The verdict and the alarm come from one call because they are one
    /// decision. Recording the check and setting [`Report::insecure`] as two
    /// steps is a step that can be forgotten, and forgetting it turns "anybody
    /// who can reach this address can run commands on this computer" into
    /// "something is unfinished" — the distinction the module doc calls one exit
    /// code wide.
    pub fn record_auth(&mut self, claim: &str, code: Option<u16>) -> Verdict {
        let (verdict, insecure) = unauthenticated(code);
        self.insecure |= insecure;
        self.record(Check {
            name: "auth",
            claim: claim.to_string(),
            verdict,
            detail: code.map(|code| format!("an unauthenticated request answered {code}")),
            explains_itself: false,
        });
        verdict
    }

    /// How many came out that way.
    pub fn count(&self, verdict: Verdict) -> usize {
        self.checks
            .iter()
            .filter(|check| check.verdict == verdict)
            .count()
    }

    /// The one line at the bottom.
    pub fn summary(&self) -> String {
        format!(
            "{} ok, {} failed, {} skipped, {} unknown",
            self.count(Verdict::Passed),
            self.count(Verdict::Failed),
            self.count(Verdict::Skipped),
            self.count(Verdict::Unknown),
        )
    }

    /// What the whole step came to.
    ///
    /// Everything this step can be unhappy about answers [`Outcome::Unfinished`]
    /// — a capability that did not work, a check that could not be made — and
    /// only the lock being off answers [`Outcome::Insecure`]. That distinction is
    /// one exit code wide and it is the whole reason the step exists.
    pub fn outcome(&self) -> Outcome {
        if self.insecure {
            return Outcome::Insecure;
        }
        if self.count(Verdict::Failed) > 0 || self.count(Verdict::Unknown) > 0 {
            return Outcome::Unfinished;
        }
        Outcome::Done
    }
}

/// What to say when an unauthenticated request was answered in full.
///
/// Worth saying at length, and worth saying in the second person. Anybody who
/// can reach that address can run commands on this computer, which is the worst
/// thing this project can do to somebody.
pub fn insecure_warning(url: &str) -> Vec<String> {
    vec![
        "STOP. Something answered a request that carried no key, and".to_string(),
        format!("answered it in full. Whatever is on {url} can be"),
        "driven by anybody who can reach that address, and driving".to_string(),
        "ayeaye means running commands on this computer.".to_string(),
        "Either something else is listening on that port, or the key".to_string(),
        "has been switched off. Do not open this from your phone until".to_string(),
        "you know which.".to_string(),
    ]
}

/// Is the service running?
///
/// Four answers, as `_health_check_service` has four, and they are not three:
///
/// - **no manager** (`has_manager` false) — skipped. A machine with no user
///   service manager is not a machine with a broken service; ayeaye started by
///   hand is a supported way to use it.
/// - **a manager, and no command to run** (`asked` is `None`) — unknown. This is
///   reachable: a Mac whose `id` would not answer has a launchd and no domain to
///   address, so `Session::command` refuses. Something was asked for and setup
///   could not tell, which is not the same as nothing having been asked for.
/// - **the command ran** — passed or failed.
pub fn service(has_manager: bool, asked: Option<bool>) -> Verdict {
    match (has_manager, asked) {
        (false, _) => Verdict::Skipped,
        (true, None) => Verdict::Unknown,
        (true, Some(true)) => Verdict::Passed,
        (true, Some(false)) => Verdict::Failed,
    }
}

/// What a passing service check is actually worth, which differs by platform.
///
/// `systemctl --user status` succeeds only for a unit that is *active*.
/// `launchctl print` succeeds for a job launchd has merely loaded, which
/// includes one that started, crashed and has not been retried. Claiming "and is
/// running now" from that would be claiming more than the command answered;
/// whether ayeaye is really up is [`local`]'s business, and it asks over HTTP.
pub fn service_claim(launchd: bool) -> &'static str {
    if launchd {
        "ayeaye is registered to start when you log in"
    } else {
        "ayeaye starts when you log in, and is running now"
    }
}

/// Does the program answer on this computer at all?
///
/// `None` is no answer of any kind — no curl, or nothing listening — and it is
/// never a pass.
pub fn local(code: Option<u16>) -> Verdict {
    match code {
        None => Verdict::Unknown,
        Some(code) if (200..400).contains(&code) => Verdict::Passed,
        Some(_) => Verdict::Failed,
    }
}

/// Is the lock on?
///
/// The one check that asserts rather than measures, and the only one that can
/// make the whole step fail. The four answers are genuinely four:
///
/// - **401** — refused for the right reason. The lock is on.
/// - **403** — refused for the *other* reason, most likely the host gate. The
///   lock may well be on; this request never got far enough to find out, so the
///   honest answer is that setup could not tell.
/// - **2xx** — answered in full, with no key. The lock is off.
/// - anything else — not a refusal, so not a pass.
pub fn unauthenticated(code: Option<u16>) -> (Verdict, bool) {
    match code {
        None => (Verdict::Unknown, false),
        Some(401) => (Verdict::Passed, false),
        Some(403) => (Verdict::Unknown, false),
        Some(code) if (200..300).contains(&code) => (Verdict::Failed, true),
        Some(_) => (Verdict::Failed, false),
    }
}

/// Host validation, asserted in both directions.
///
/// `configured` is one status per address that was configured, and `stranger` is
/// the status for an address nobody configured. **Only the second half proves
/// anything**: a server that accepts everything passes the first half perfectly.
///
/// `None` anywhere is a request that could not be made, and the whole check
/// becomes unknown — a partial answer to a question about what is refused is not
/// an answer.
pub fn hosts(configured: &[Option<u16>], stranger: Option<u16>) -> Verdict {
    if configured.is_empty() {
        return Verdict::Skipped;
    }
    if configured.iter().any(Option::is_none) || stranger.is_none() {
        return Verdict::Unknown;
    }
    let own_addresses_accepted = configured.iter().flatten().all(|code| *code != 403);
    let stranger_refused = stranger == Some(403);
    if own_addresses_accepted && stranger_refused {
        Verdict::Passed
    } else {
        Verdict::Failed
    }
}

/// The https front end, whichever one is in place.
///
/// Detected and verified, never configured — a reverse proxy, a mesh network and
/// a LAN certificate are judgement calls this binary has no business making, and
/// its job is to say whether the result answers. A refusal counts as an answer:
/// without a key ayeaye is supposed to refuse, and a refusal proves the address
/// reaches it.
pub fn https(asked_for: bool, host: Option<&str>, code: Option<u16>) -> Verdict {
    if !asked_for {
        return Verdict::Skipped;
    }
    // Asked for, and setup cannot tell which address to try. Not "you did not
    // ask for this": somebody configured a front end and this could not check
    // it, which is the floor of the whole step broken from the other side.
    if host.is_none_or(str::is_empty) {
        return Verdict::Unknown;
    }
    match code {
        None => Verdict::Unknown,
        // A refusal counts. Without a key ayeaye is supposed to refuse, and a
        // refusal proves the address reaches it — `_health_is_answer` is
        // `2*|3*|401|403` and this is that list.
        Some(code) if (200..400).contains(&code) || code == 401 || code == 403 => Verdict::Passed,
        Some(_) => Verdict::Failed,
    }
}

/// The coding agents: detected and verified, never installed.
///
/// **A deliberate departure from the shell, and the reason is that the question
/// changed.** `_health_check_agents` checks the agents somebody *chose* in the
/// wizard and reports the chosen ones that are missing. Nobody chooses any more
/// — the conversation is not ported — so "you asked for codex and it is not
/// here" is a sentence with no one to say it to.
///
/// What is left is the question ayeaye actually depends on: is there *an* agent
/// for it to show you. None at all is a real failure, because the panel has
/// nothing to put in it; one is enough, and the second missing is not a fault.
///
/// `candidates` is every agent this build knows, each with whether it is on
/// `PATH`. An empty list would mean this build knows of no agents at all, which
/// is nothing to report on.
pub fn agents(candidates: &[(&str, bool)]) -> Verdict {
    if candidates.is_empty() {
        return Verdict::Skipped;
    }
    if candidates.iter().any(|(_, present)| *present) {
        Verdict::Passed
    } else {
        Verdict::Failed
    }
}

/// A mesh network, if this machine is on one.
///
/// *Detected and verified, never configured* — the criterion's exact words, and
/// the reason this only ever reads. `installed` is whether the client is on
/// `PATH` at all; `up` is what its own status command answered, and `None` there
/// is a command that could not be run or would not say.
///
/// Not installed is [`Verdict::Skipped`] and not a failure: a mesh network is one
/// of several ways to reach this machine and ayeaye has no opinion about which
/// somebody picked. Installed and *down* is a failure, because something was set
/// up and is not working — which is precisely the state the shell's own
/// tailscale step exists to notice.
pub fn mesh(installed: bool, up: Option<bool>) -> Verdict {
    match (installed, up) {
        (false, _) => Verdict::Skipped,
        (true, None) => Verdict::Unknown,
        (true, Some(true)) => Verdict::Passed,
        (true, Some(false)) => Verdict::Failed,
    }
}

/// The ticket board, when there is one to reach.
///
/// Two things have to be true and they fail differently: the program has to be
/// here, and the app has to be able to get an answer out of it. `installed` is
/// the first; `answered` is the body of a request that carried the key, which is
/// `None` when the request could not be made at all.
pub fn board(installed: bool, answered: Option<&str>) -> Verdict {
    if !installed {
        return Verdict::Skipped;
    }
    match answered {
        None => Verdict::Unknown,
        Some(body) if body.contains("\"keys\"") => Verdict::Passed,
        Some(_) => Verdict::Failed,
    }
}

/// The terminal multiplexer, without which nothing works.
///
/// Verified and never installed: the acceptance criterion is that setup prints
/// the exact command for this platform, and `machine::packages` is what produces
/// it. A missing tmux is a real failure and not an unknown — the question was
/// answered, and the answer was no.
pub fn tmux(present: bool) -> Verdict {
    if present {
        Verdict::Passed
    } else {
        Verdict::Failed
    }
}

/// Whether the inference backend is there and serving what was chosen.
///
/// `served` is the model names llama-swap answered with, or `None` when it could
/// not be asked at all — which are different facts and get different verdicts.
/// A configured model the proxy does not serve is a [`Verdict::Failed`]: it is
/// the exact shape of failure that used to be "the model is not in the store",
/// and it is the one somebody can fix.
///
/// A machine with no speech model configured is [`Verdict::Skipped`] rather than
/// failed. That is a text-only machine, which is a legitimate way to run ayeaye
/// and not a broken one.
pub fn backend(served: Option<&[String]>, wanted: &[&str]) -> Verdict {
    // Asked before the proxy is: a machine that chose no model has nothing to
    // check whether or not anything answered, and reporting "could not tell"
    // there would be an unknown about a question nobody asked.
    if wanted.is_empty() {
        return Verdict::Skipped;
    }
    let Some(served) = served else {
        return Verdict::Unknown;
    };
    if wanted
        .iter()
        .all(|name| served.iter().any(|had| had == name))
    {
        Verdict::Passed
    } else {
        Verdict::Failed
    }
}

/// Whether a configured peer answered with its own configured name.
pub fn peer(expected: &str, body: Option<&str>) -> (Verdict, Option<String>) {
    let Some(body) = body else {
        return (Verdict::Failed, None);
    };
    let returned = crate::json::parse(body).ok().and_then(|body| {
        body.get("host")
            .and_then(crate::json::Value::text)
            .map(str::to_string)
    });
    match returned.as_deref() {
        Some(returned) if returned == expected => (Verdict::Passed, None),
        Some(returned) => (
            Verdict::Failed,
            Some(format!(
                "configured as {expected}, but answered as {returned}"
            )),
        ),
        None => (
            Verdict::Failed,
            Some("it did not answer with a host name".to_string()),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Check, Outcome, Report, Verdict, agents, backend, board, hosts, https, insecure_warning,
        local, mesh, peer, service, service_claim, tmux, unauthenticated,
    };

    /// The captured probe output, reaching this crate the only way it may.
    ///
    /// `machine::fixture!` cannot be reused: the relative path in it resolves
    /// against the file the macro is expanded in, and every module using that
    /// one sits a directory below `src/` while this sits in it.
    fn check(name: &'static str, verdict: Verdict) -> Check {
        Check {
            name,
            claim: "something".to_string(),
            verdict,
            detail: None,
            explains_itself: false,
        }
    }

    // AYEAYE-62 — the four marks, which the whole step exists to keep apart.
    // Three of them are the ticket's three; the fourth is "you did not ask for
    // this", and collapsing it into "setup could not tell" would report a
    // capability nobody wanted as one setup failed to check.
    #[test]
    fn the_four_marks_are_four_and_none_reads_as_another() {
        assert_eq!(Verdict::Passed.mark(), "ok");
        assert_eq!(Verdict::Failed.mark(), "FAILED");
        assert_eq!(Verdict::Skipped.mark(), "skipped");
        assert_eq!(Verdict::Unknown.mark(), "unknown");
        let marks = [
            Verdict::Passed.mark(),
            Verdict::Failed.mark(),
            Verdict::Skipped.mark(),
            Verdict::Unknown.mark(),
        ];
        for (at, mark) in marks.iter().enumerate() {
            assert!(
                !marks[at + 1..].contains(mark),
                "two verdicts print the same mark: {mark}"
            );
        }
        // The two that get mistaken for each other are never printed bare.
        assert_eq!(Verdict::Skipped.because(), Some("you did not ask for this"));
        assert_eq!(
            Verdict::Unknown.because(),
            Some("setup could not check this")
        );
        assert_eq!(Verdict::Passed.because(), None);
        assert!(
            check("x", Verdict::Unknown)
                .line()
                .contains("could not check")
        );
        assert!(check("x", Verdict::Skipped).line().contains("did not ask"));
    }

    // AYEAYE-62 — the acceptance criterion, stated as the property rather than
    // as a case: a check that could not run is never rendered as one that
    // passed, whichever way it is looked at.
    #[test]
    fn a_check_that_could_not_run_is_never_a_check_that_passed() {
        let mut report = Report::default();
        report.record(check("a", Verdict::Unknown));
        report.record(check("b", Verdict::Skipped));
        assert_eq!(report.count(Verdict::Passed), 0);
        assert_eq!(report.outcome(), Outcome::Unfinished);
        assert_eq!(report.summary(), "0 ok, 0 failed, 1 skipped, 1 unknown");
    }

    // AYEAYE-62 — a skipped check is finished business. A run made of nothing
    // but "you did not ask for that" is a run with nothing left to do, and
    // reporting it as unfinished would nag somebody forever about a machine that
    // is fine.
    #[test]
    fn a_run_of_nothing_but_skips_is_finished() {
        let mut report = Report::default();
        report.record(check("a", Verdict::Skipped));
        report.record(check("b", Verdict::Passed));
        assert_eq!(report.outcome(), Outcome::Done);
    }

    #[test]
    fn a_peer_must_answer_with_its_configured_name() {
        assert_eq!(
            peer("gpu", Some(r#"{"host":"gpu","panes":[]}"#)),
            (Verdict::Passed, None)
        );
        let mismatch = peer("gpu", Some(r#"{"host":"render","panes":[]}"#));
        assert_eq!(mismatch.0, Verdict::Failed);
        assert_eq!(
            mismatch.1.as_deref(),
            Some("configured as gpu, but answered as render")
        );
        assert_eq!(peer("gpu", None).0, Verdict::Failed);
        assert_eq!(peer("gpu", Some(r#"{"panes":[]}"#)).0, Verdict::Failed);
    }

    // AYEAYE-62 — the one assertion in the whole step, and its four answers.
    // 200 is the worst thing this project can do to somebody: whatever is on
    // that address can be driven by anybody who can reach it.
    #[test]
    fn a_request_with_no_key_must_be_refused_and_a_200_is_the_alarm() {
        assert_eq!(unauthenticated(Some(401)), (Verdict::Passed, false));
        // Refused, but for the other reason: this request never got far enough
        // to find out whether the lock is on.
        assert_eq!(unauthenticated(Some(403)), (Verdict::Unknown, false));
        assert_eq!(unauthenticated(Some(200)), (Verdict::Failed, true));
        assert_eq!(unauthenticated(Some(204)), (Verdict::Failed, true));
        assert_eq!(unauthenticated(Some(500)), (Verdict::Failed, false));
        // A redirect is not "answered it in full". The shell's window is `2*`
        // and this is that window: widening it would raise the loudest alarm
        // this program has over a 302, which is how an alarm stops being
        // believed.
        assert_eq!(unauthenticated(Some(302)), (Verdict::Failed, false));
        assert_eq!(unauthenticated(Some(399)), (Verdict::Failed, false));
        assert_eq!(unauthenticated(Some(299)), (Verdict::Failed, true));
        assert_eq!(unauthenticated(None), (Verdict::Unknown, false));
    }

    // AYEAYE-62 — and it is the one verdict that fails the step outright.
    // Everything else this step can be unhappy about leaves work outstanding;
    // that distinction is one exit code wide.
    #[test]
    fn the_lock_being_off_is_the_only_thing_that_fails_the_step() {
        let mut unfinished = Report::default();
        unfinished.record(check("a", Verdict::Failed));
        unfinished.record(check("b", Verdict::Unknown));
        assert_eq!(unfinished.outcome(), Outcome::Unfinished);

        // Through the one door, so the verdict and the alarm cannot come apart.
        let mut insecure = Report::default();
        assert_eq!(
            insecure.record_auth("the lock is on", Some(200)),
            Verdict::Failed
        );
        assert_eq!(insecure.outcome(), Outcome::Insecure);
        assert!(
            insecure.checks[0].detail.is_some(),
            "the status is the evidence"
        );

        let mut locked = Report::default();
        assert_eq!(
            locked.record_auth("the lock is on", Some(401)),
            Verdict::Passed
        );
        assert_eq!(locked.outcome(), Outcome::Done);

        let mut unasked = Report::default();
        assert_eq!(
            unasked.record_auth("the lock is on", None),
            Verdict::Unknown
        );
        assert_eq!(unasked.outcome(), Outcome::Unfinished, "and never Done");
        assert!(
            insecure_warning("http://127.0.0.1:8912")
                .join(" ")
                .contains("http://127.0.0.1:8912")
        );
    }

    // AYEAYE-62 — no answer at all is never a pass. "setup has no curl" is not a
    // passing grade, and calling it one would be the worst answer available.
    #[test]
    fn no_answer_at_all_is_unknown_and_not_a_pass() {
        assert_eq!(local(None), Verdict::Unknown);
        assert_eq!(local(Some(200)), Verdict::Passed);
        assert_eq!(local(Some(302)), Verdict::Passed);
        assert_eq!(
            local(Some(401)),
            Verdict::Failed,
            "the door answered, and this check is about the page"
        );
        assert_eq!(local(Some(502)), Verdict::Failed);
    }

    // AYEAYE-62 — only the second half of the host check proves anything. A
    // server that accepts everything passes the first half perfectly, which is
    // exactly the bug the check exists to catch.
    #[test]
    fn a_server_that_accepts_everything_fails_the_host_check() {
        assert_eq!(hosts(&[Some(200)], Some(403)), Verdict::Passed);
        assert_eq!(
            hosts(&[Some(200)], Some(200)),
            Verdict::Failed,
            "an address nobody configured was accepted"
        );
        assert_eq!(
            hosts(&[Some(403)], Some(403)),
            Verdict::Failed,
            "it refused its own configured address"
        );
        assert_eq!(hosts(&[Some(200), Some(403)], Some(403)), Verdict::Failed);
        assert_eq!(hosts(&[], Some(403)), Verdict::Skipped);
    }

    // AYEAYE-62 — a partial answer to a question about what is refused is not an
    // answer. One request that could not be made makes the whole check unknown,
    // rather than a pass over whichever half did answer.
    #[test]
    fn a_host_check_that_could_not_be_finished_is_unknown() {
        assert_eq!(hosts(&[None], Some(403)), Verdict::Unknown);
        assert_eq!(hosts(&[Some(200)], None), Verdict::Unknown);
        assert_eq!(hosts(&[Some(200), None], Some(403)), Verdict::Unknown);
    }

    // AYEAYE-62 — the front end is detected and verified, never configured, and
    // a refusal counts as an answer: without a key ayeaye is supposed to refuse,
    // and a refusal proves the address reaches it.
    #[test]
    fn an_https_front_end_is_verified_and_a_refusal_proves_it_answers() {
        // Nobody asked for a front end. The mode that keeps ayeaye on this
        // computer has none by design.
        assert_eq!(https(false, None, Some(200)), Verdict::Skipped);
        assert_eq!(
            https(false, Some("box.example"), Some(200)),
            Verdict::Skipped
        );
        // Asked for, and there is no address to try. `_health_check_https`
        // answers unknown here, and it matters: somebody *did* ask for this, and
        // rendering it as "you did not ask" is the criterion's floor broken from
        // the other side.
        assert_eq!(https(true, None, Some(200)), Verdict::Unknown);
        assert_eq!(https(true, Some(""), Some(200)), Verdict::Unknown);

        assert_eq!(https(true, Some("box.example"), Some(200)), Verdict::Passed);
        assert_eq!(https(true, Some("box.example"), Some(302)), Verdict::Passed);
        // Both refusals count, and for the same reason: `_health_is_answer` is
        // `2*|3*|401|403`, because a refusal proves the address reaches ayeaye.
        // A reverse proxy answering 403 to an unauthenticated request is a
        // working front end, not a broken one.
        assert_eq!(https(true, Some("box.example"), Some(401)), Verdict::Passed);
        assert_eq!(https(true, Some("box.example"), Some(403)), Verdict::Passed);
        assert_eq!(https(true, Some("box.example"), Some(502)), Verdict::Failed);
        assert_eq!(https(true, Some("box.example"), Some(404)), Verdict::Failed);
        assert_eq!(https(true, Some("box.example"), None), Verdict::Unknown);
    }

    // AYEAYE-62 — a machine with no service manager is skipped and not failed:
    // ayeaye started by hand is a supported way to use it, which is the whole of
    // what AYEAYE-61 left for this ticket.
    #[test]
    fn a_machine_with_no_service_manager_is_skipped_and_not_failed() {
        assert_eq!(service(false, None), Verdict::Skipped);
        assert_eq!(
            service(false, Some(false)),
            Verdict::Skipped,
            "there is no manager, so nothing it might have answered matters"
        );
        assert_eq!(service(true, Some(true)), Verdict::Passed);
        assert_eq!(service(true, Some(false)), Verdict::Failed);
        // A manager, and no command to run against it. Reachable: a Mac whose
        // `id` will not answer has a launchd and no domain to address, so
        // Session::command refuses. Something was asked for and setup could not
        // tell — which is not the same fact as nothing having been asked for.
        assert_eq!(service(true, None), Verdict::Unknown);
    }

    // AYEAYE-62 — and what a pass is worth differs by platform, so the sentence
    // does too. `launchctl print` succeeds for a job that started, crashed and
    // has not been retried.
    #[test]
    fn the_service_claim_says_only_what_the_command_answered() {
        assert!(service_claim(false).contains("is running now"));
        assert!(!service_claim(true).contains("is running now"));
        assert!(service_claim(true).contains("registered"));
    }

    // AYEAYE-62 — the agents are detected and verified, never installed. A
    // deliberate departure from the shell, because the question changed:
    // `_health_check_agents` reports the agents somebody *chose* and nobody
    // chooses any more, so "you asked for codex and it is not here" is a sentence
    // with no one to say it to. What is left is what ayeaye actually depends on.
    #[test]
    fn a_machine_with_no_coding_agent_at_all_is_a_panel_with_nothing_in_it() {
        // None anywhere: the thing ayeaye exists to show you is not here, and
        // that is a real failure rather than a preference.
        assert_eq!(
            agents(&[("claude", false), ("codex", false)]),
            Verdict::Failed
        );
        // One is enough, and the second missing is not a fault.
        assert_eq!(
            agents(&[("claude", true), ("codex", false)]),
            Verdict::Passed
        );
        assert_eq!(
            agents(&[("claude", false), ("codex", true)]),
            Verdict::Passed
        );
        assert_eq!(
            agents(&[("claude", true), ("codex", true)]),
            Verdict::Passed
        );
        // A build that knows of no agents has nothing to report on.
        assert_eq!(agents(&[]), Verdict::Skipped);
    }

    // AYEAYE-62 — a mesh network is detected and verified and never configured.
    // Not installed is not a failure: it is one of several ways to reach this
    // machine and ayeaye has no opinion about which somebody picked. Installed
    // and down *is* a failure, because something was set up and is not working.
    #[test]
    fn a_mesh_network_is_verified_where_there_is_one_and_never_configured() {
        assert_eq!(mesh(false, None), Verdict::Skipped);
        assert_eq!(
            mesh(false, Some(false)),
            Verdict::Skipped,
            "not installed is not installed, whatever else answered"
        );
        assert_eq!(mesh(true, Some(true)), Verdict::Passed);
        assert_eq!(mesh(true, Some(false)), Verdict::Failed);
        assert_eq!(
            mesh(true, None),
            Verdict::Unknown,
            "installed, and its own status would not say"
        );
    }

    // AYEAYE-62 — the board fails in two different ways, and they are different
    // facts: the program is not here, or it is here and the app cannot get an
    // answer out of it.
    #[test]
    fn the_board_is_checked_by_what_the_app_can_get_out_of_it() {
        assert_eq!(board(false, None), Verdict::Skipped);
        assert_eq!(
            board(true, Some("{\"keys\": [\"AYEAYE\"]}")),
            Verdict::Passed
        );
        assert_eq!(
            board(true, Some("{\"error\": \"no\"}")),
            Verdict::Failed,
            "cliban is here and the app could not read it"
        );
        assert_eq!(board(true, None), Verdict::Unknown, "no answer at all");
    }

    // AYEAYE-62 — tmux is a real answer either way. The question was asked and
    // answered, so a missing one is a failure and not an unknown.
    #[test]
    fn a_missing_multiplexer_is_a_failure_and_not_an_unknown() {
        assert_eq!(tmux(true), Verdict::Passed);
        assert_eq!(tmux(false), Verdict::Failed);
    }

    // AYEAYE-101 — the acceleration check went with candle. What replaced it is
    // the question that actually stops a dictation: is the backend there, and is
    // it serving the models named in the config file.
    #[test]
    fn a_backend_serving_what_was_chosen_passes_and_one_that_is_not_fails() {
        let served = ["whisper".to_string(), "qwen".to_string()];

        assert_eq!(
            backend(Some(&served), &["whisper", "qwen"]),
            Verdict::Passed
        );
        assert_eq!(backend(Some(&served), &["whisper"]), Verdict::Passed);
        // One missing is a failure, not a partial pass: the dictation that asks
        // for it gets a 400 and no words.
        assert_eq!(
            backend(Some(&served), &["whisper", "llama"]),
            Verdict::Failed
        );
        assert_eq!(backend(Some(&[]), &["whisper"]), Verdict::Failed);
    }

    // AYEAYE-101 — "could not ask" and "asked, and no" are different facts and
    // neither may wear the other's mark. A proxy that is not running is unknown
    // rather than failed: nothing has been shown to be misconfigured.
    #[test]
    fn a_backend_that_could_not_be_asked_is_unknown_rather_than_failed() {
        assert_eq!(backend(None, &["whisper"]), Verdict::Unknown);
        // Except when nothing was configured: that is skipped whether or not
        // the proxy answered, because the question was never asked.
        assert_eq!(backend(None, &[]), Verdict::Skipped);
    }

    // AYEAYE-101 — a machine with no model configured runs text-only, which is
    // a legitimate way to run ayeaye. Failing it would nag somebody about a
    // feature they did not ask for.
    #[test]
    fn a_machine_with_no_model_configured_is_skipped_rather_than_failed() {
        assert_eq!(
            backend(Some(&["whisper".to_string()]), &[]),
            Verdict::Skipped
        );
    }
}
