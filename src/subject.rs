//! Event and command subjects, and the filters subscriptions are made of.
//!
//! Every event has a subject: dot-separated tokens under `dev.enody.event`,
//! one level per enum it sits in, such as `dev.enody.event.host.fixture.count`.
//! A token is lowercase words joined by hyphens. Each enum's subject is a node
//! below the subject of the enum holding it, and each event adds its own, so a
//! level names only its own token. Commands have subjects the same way, under
//! `dev.enody.command`, but no runtime pushes them, so no subscription takes
//! one yet. A filter is a subject pattern in the NATS style: `*` stands for any
//! one token and a final `>` for one or more.
//!
//! ```
//! use enody::message::{Configuration, FixtureEvent, FixtureState, Flux};
//! use enody::subject::Subscribable;
//!
//! let state = FixtureState::new(Configuration::Blackbody(2700.0), Flux::Relative(0.5));
//! let subject = FixtureEvent::State(state).subject();
//! assert_eq!(subject.to_string(), "dev.enody.event.fixture.state");
//! assert!(FixtureEvent::filter().matches(subject)); // dev.enody.event.fixture.>
//! ```

use core::fmt::{self, Write};

use heapless::String;
use serde::{Deserialize, Serialize};

use crate::message::{
    Command, EmitterCommand, EmitterEvent, EnvironmentCommand, EnvironmentEvent,
    EnvironmentFixtureCommand, EnvironmentFixtureEvent, EnvironmentRuntimeCommand,
    EnvironmentRuntimeEvent, Event, FixtureCommand, FixtureEvent, FixtureSourceCommand,
    FixtureSourceEvent, GestureEvent, HostCommand, HostEvent, HostFixtureCommand, HostFixtureEvent,
    NetworkCommand, NetworkEvent, NetworkInterfaceCommand, NetworkInterfaceEvent, RuntimeCommand,
    RuntimeEnvironmentCommand, RuntimeEnvironmentEvent, RuntimeEvent, SettingCommand, SettingEvent,
    SourceCommand, SourceEmitterCommand, SourceEmitterEvent, SourceEvent, SpectralDataCommand,
    SpectralDataEvent, SubscriptionCommand, SubscriptionEvent, TokenCommand, TokenEvent,
};

/// Longest subject pattern a filter carries.
pub const SUBJECT_MAX_LEN: usize = 56;

/// The subject of one kind of event, or of every event below it: a node under
/// its parent's subject. It prints as dot-separated tokens.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Subject {
    parent: Option<&'static Subject>,
    node: &'static str,
}

impl Subject {
    /// The subject named `node` below this one.
    const fn child(&'static self, node: &'static str) -> Subject {
        Subject {
            parent: Some(self),
            node,
        }
    }

    /// A filter for exactly this subject.
    pub fn filter(self) -> Filter {
        Filter::Subject(render(format_args!("{self}")))
    }

    /// A filter for every subject below this one.
    pub fn all(self) -> Filter {
        Filter::Subject(render(format_args!("{self}.>")))
    }
}

impl fmt::Display for Subject {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        if let Some(parent) = self.parent {
            write!(f, "{parent}.")?;
        }
        f.write_str(self.node)
    }
}

impl fmt::Debug for Subject {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

/// A subject, or a pattern made from one, as a filter carries it.
fn render(tokens: fmt::Arguments) -> String<SUBJECT_MAX_LEN> {
    let mut rendered = String::new();
    rendered
        .write_fmt(tokens)
        .expect("every subject fits a filter");
    rendered
}

/// What a subscribed session asks to be told about.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub enum Filter {
    /// Events whose subject matches this pattern.
    Subject(String<SUBJECT_MAX_LEN>),
}

impl Filter {
    /// Whether an event with this subject passes the filter.
    pub fn matches(&self, subject: Subject) -> bool {
        match self {
            Self::Subject(pattern) => subject_matches(pattern, &render(format_args!("{subject}"))),
        }
    }
}

/// NATS rules: `*` matches one token, `>` matches the rest and must come last.
fn subject_matches(pattern: &str, subject: &str) -> bool {
    let (mut pattern, mut subject) = (pattern.split('.'), subject.split('.'));
    loop {
        match (pattern.next(), subject.next()) {
            (Some(">"), Some(_)) => return pattern.next().is_none(),
            (Some("*"), Some(_)) => {}
            (Some(a), Some(b)) if a == b => {}
            (None, None) => return true,
            _ => return false,
        }
    }
}

/// An event or command type whose values each carry a subject.
pub trait Subscribable {
    /// The subject every value of this type sits under, a node below the
    /// subject of the enum holding this one.
    const SUBJECT: Subject;

    /// This value's subject.
    fn subject(&self) -> Subject;

    /// A filter for every value of this type.
    fn filter() -> Filter {
        Self::SUBJECT.all()
    }
}

impl Subscribable for Event {
    const SUBJECT: Subject = Subject {
        parent: None,
        node: "dev.enody.event",
    };

    fn subject(&self) -> Subject {
        match self {
            Self::Error(_) => Self::SUBJECT.child("error"),
            Self::Internal => Self::SUBJECT.child("internal"),
            Self::Host(event) => event.subject(),
            Self::Runtime(event) => event.subject(),
            Self::Environment(event) => event.subject(),
            Self::Fixture(event) => event.subject(),
            Self::Source(event) => event.subject(),
            Self::Emitter(event) => event.subject(),
        }
    }
}

impl Subscribable for HostEvent {
    const SUBJECT: Subject = Event::SUBJECT.child("host");

    fn subject(&self) -> Subject {
        match self {
            Self::Info(_) => Self::SUBJECT.child("info"),
            Self::Fixture(event) => event.subject(),
            Self::Network(event) => event.subject(),
        }
    }
}

impl Subscribable for HostFixtureEvent {
    const SUBJECT: Subject = HostEvent::SUBJECT.child("fixture");

    fn subject(&self) -> Subject {
        match self {
            Self::Count(_) => Self::SUBJECT.child("count"),
            Self::Info(_) => Self::SUBJECT.child("info"),
        }
    }
}

impl Subscribable for NetworkEvent {
    const SUBJECT: Subject = HostEvent::SUBJECT.child("network");

    fn subject(&self) -> Subject {
        match self {
            Self::Interface(event) => event.subject(),
            Self::ScanStart(_) => Self::SUBJECT.child("scan-start"),
            Self::ScanComplete(_) => Self::SUBJECT.child("scan-complete"),
            Self::JoinStart(_) => Self::SUBJECT.child("join-start"),
            Self::JoinComplete(_) => Self::SUBJECT.child("join-complete"),
        }
    }
}

impl Subscribable for NetworkInterfaceEvent {
    const SUBJECT: Subject = NetworkEvent::SUBJECT.child("interface");

    fn subject(&self) -> Subject {
        match self {
            Self::Count(_) => Self::SUBJECT.child("count"),
            Self::Info(_) => Self::SUBJECT.child("info"),
        }
    }
}

impl Subscribable for RuntimeEvent {
    const SUBJECT: Subject = Event::SUBJECT.child("runtime");

    fn subject(&self) -> Subject {
        match self {
            Self::Info(_) => Self::SUBJECT.child("info"),
            Self::Log(_) => Self::SUBJECT.child("log"),
            Self::Host(_) => Self::SUBJECT.child("host"),
            Self::Environment(event) => event.subject(),
            Self::Setting(event) => event.subject(),
            Self::Token(event) => event.subject(),
            Self::Subscription(event) => event.subject(),
            Self::Gesture(event) => event.subject(),
        }
    }
}

impl Subscribable for RuntimeEnvironmentEvent {
    const SUBJECT: Subject = RuntimeEvent::SUBJECT.child("environment");

    fn subject(&self) -> Subject {
        match self {
            Self::Count(_) => Self::SUBJECT.child("count"),
            Self::Info(_) => Self::SUBJECT.child("info"),
        }
    }
}

impl Subscribable for SettingEvent {
    const SUBJECT: Subject = RuntimeEvent::SUBJECT.child("setting");

    fn subject(&self) -> Subject {
        match self {
            Self::Get(_, _) => Self::SUBJECT.child("get"),
            Self::Set(_) => Self::SUBJECT.child("set"),
            Self::Delete(_) => Self::SUBJECT.child("delete"),
            Self::Reset => Self::SUBJECT.child("reset"),
        }
    }
}

impl Subscribable for TokenEvent {
    const SUBJECT: Subject = RuntimeEvent::SUBJECT.child("token");

    fn subject(&self) -> Subject {
        match self {
            Self::GenerateStart => Self::SUBJECT.child("generate-start"),
            Self::GenerateApproval(_) => Self::SUBJECT.child("generate-approval"),
            Self::Generated(_) => Self::SUBJECT.child("generated"),
            Self::Revoked(_) => Self::SUBJECT.child("revoked"),
            Self::RevokedAll => Self::SUBJECT.child("revoked-all"),
        }
    }
}

impl Subscribable for SubscriptionEvent {
    const SUBJECT: Subject = RuntimeEvent::SUBJECT.child("subscription");

    fn subject(&self) -> Subject {
        match self {
            Self::Count(_) => Self::SUBJECT.child("count"),
            Self::Info(_) => Self::SUBJECT.child("info"),
            Self::Add(_) => Self::SUBJECT.child("add"),
            Self::Remove(_) => Self::SUBJECT.child("remove"),
            Self::Clear => Self::SUBJECT.child("clear"),
        }
    }
}

impl Subscribable for GestureEvent {
    const SUBJECT: Subject = RuntimeEvent::SUBJECT.child("gesture");

    fn subject(&self) -> Subject {
        match self {
            Self::Tap(_) => Self::SUBJECT.child("tap"),
            Self::Hold(_) => Self::SUBJECT.child("hold"),
            Self::HoldEnd => Self::SUBJECT.child("hold-end"),
        }
    }
}

impl Subscribable for EnvironmentEvent {
    const SUBJECT: Subject = Event::SUBJECT.child("environment");

    fn subject(&self) -> Subject {
        match self {
            Self::Info(_) => Self::SUBJECT.child("info"),
            Self::Display(_, _) => Self::SUBJECT.child("display"),
            Self::Runtime(event) => event.subject(),
            Self::Fixture(event) => event.subject(),
        }
    }
}

impl Subscribable for EnvironmentRuntimeEvent {
    const SUBJECT: Subject = EnvironmentEvent::SUBJECT.child("runtime");

    fn subject(&self) -> Subject {
        match self {
            Self::Count(_) => Self::SUBJECT.child("count"),
            Self::Info(_) => Self::SUBJECT.child("info"),
        }
    }
}

impl Subscribable for EnvironmentFixtureEvent {
    const SUBJECT: Subject = EnvironmentEvent::SUBJECT.child("fixture");

    fn subject(&self) -> Subject {
        match self {
            Self::Count(_) => Self::SUBJECT.child("count"),
            Self::Info(_, _) => Self::SUBJECT.child("info"),
        }
    }
}

impl Subscribable for FixtureEvent {
    const SUBJECT: Subject = Event::SUBJECT.child("fixture");

    fn subject(&self) -> Subject {
        match self {
            Self::Info(_) => Self::SUBJECT.child("info"),
            Self::Display(_, _) => Self::SUBJECT.child("display"),
            Self::Source(event) => event.subject(),
            Self::State(_) => Self::SUBJECT.child("state"),
            Self::TransitionStart(_, _) => Self::SUBJECT.child("transition-start"),
            Self::TransitionEnd(_, _) => Self::SUBJECT.child("transition-end"),
        }
    }
}

impl Subscribable for FixtureSourceEvent {
    const SUBJECT: Subject = FixtureEvent::SUBJECT.child("source");

    fn subject(&self) -> Subject {
        match self {
            Self::Count(_) => Self::SUBJECT.child("count"),
            Self::Info(_) => Self::SUBJECT.child("info"),
        }
    }
}

impl Subscribable for SourceEvent {
    const SUBJECT: Subject = Event::SUBJECT.child("source");

    fn subject(&self) -> Subject {
        match self {
            Self::Info(_) => Self::SUBJECT.child("info"),
            Self::Display(_, _) => Self::SUBJECT.child("display"),
            Self::Emitter(event) => event.subject(),
            Self::State(_) => Self::SUBJECT.child("state"),
            Self::TransitionStart(_, _) => Self::SUBJECT.child("transition-start"),
            Self::TransitionEnd(_, _) => Self::SUBJECT.child("transition-end"),
        }
    }
}

impl Subscribable for SourceEmitterEvent {
    const SUBJECT: Subject = SourceEvent::SUBJECT.child("emitter");

    fn subject(&self) -> Subject {
        match self {
            Self::Count(_) => Self::SUBJECT.child("count"),
            Self::Info(_) => Self::SUBJECT.child("info"),
        }
    }
}

impl Subscribable for EmitterEvent {
    const SUBJECT: Subject = Event::SUBJECT.child("emitter");

    fn subject(&self) -> Subject {
        match self {
            Self::Info(_) => Self::SUBJECT.child("info"),
            Self::FluxSet(_) => Self::SUBJECT.child("flux-set"),
            Self::SpectralData(event) => event.subject(),
            Self::State(_) => Self::SUBJECT.child("state"),
        }
    }
}

impl Subscribable for SpectralDataEvent {
    const SUBJECT: Subject = EmitterEvent::SUBJECT.child("spectral-data");

    fn subject(&self) -> Subject {
        match self {
            Self::Info(_) => Self::SUBJECT.child("info"),
            Self::Sample(_) => Self::SUBJECT.child("sample"),
            Self::SampleBatch(_) => Self::SUBJECT.child("sample-batch"),
        }
    }
}

impl Subscribable for Command {
    const SUBJECT: Subject = Subject {
        parent: None,
        node: "dev.enody.command",
    };

    fn subject(&self) -> Subject {
        match self {
            Self::Internal => Self::SUBJECT.child("internal"),
            Self::Host(command) => command.subject(),
            Self::Runtime(command) => command.subject(),
            Self::Environment(command) => command.subject(),
            Self::Fixture(command) => command.subject(),
            Self::Source(command) => command.subject(),
            Self::Emitter(command) => command.subject(),
        }
    }
}

impl Subscribable for HostCommand {
    const SUBJECT: Subject = Command::SUBJECT.child("host");

    fn subject(&self) -> Subject {
        match self {
            Self::Info => Self::SUBJECT.child("info"),
            Self::Fixture(command) => command.subject(),
            Self::Network(command) => command.subject(),
        }
    }
}

impl Subscribable for HostFixtureCommand {
    const SUBJECT: Subject = HostCommand::SUBJECT.child("fixture");

    fn subject(&self) -> Subject {
        match self {
            Self::Count => Self::SUBJECT.child("count"),
            Self::Info(_) => Self::SUBJECT.child("info"),
        }
    }
}

impl Subscribable for NetworkCommand {
    const SUBJECT: Subject = HostCommand::SUBJECT.child("network");

    fn subject(&self) -> Subject {
        match self {
            Self::Interface(command) => command.subject(),
            Self::Scan(_, _) => Self::SUBJECT.child("scan"),
            Self::Join(_, _, _) => Self::SUBJECT.child("join"),
        }
    }
}

impl Subscribable for NetworkInterfaceCommand {
    const SUBJECT: Subject = NetworkCommand::SUBJECT.child("interface");

    fn subject(&self) -> Subject {
        match self {
            Self::Count => Self::SUBJECT.child("count"),
            Self::Info(_) => Self::SUBJECT.child("info"),
        }
    }
}

impl Subscribable for RuntimeCommand {
    const SUBJECT: Subject = Command::SUBJECT.child("runtime");

    fn subject(&self) -> Subject {
        match self {
            Self::Info => Self::SUBJECT.child("info"),
            Self::Host => Self::SUBJECT.child("host"),
            Self::Environment(command) => command.subject(),
            Self::Setting(command) => command.subject(),
            Self::Token(command) => command.subject(),
            Self::Subscription(command) => command.subject(),
        }
    }
}

impl Subscribable for RuntimeEnvironmentCommand {
    const SUBJECT: Subject = RuntimeCommand::SUBJECT.child("environment");

    fn subject(&self) -> Subject {
        match self {
            Self::Count => Self::SUBJECT.child("count"),
            Self::Info(_) => Self::SUBJECT.child("info"),
        }
    }
}

impl Subscribable for SettingCommand {
    const SUBJECT: Subject = RuntimeCommand::SUBJECT.child("setting");

    fn subject(&self) -> Subject {
        match self {
            Self::Get(_) => Self::SUBJECT.child("get"),
            Self::Set(_, _) => Self::SUBJECT.child("set"),
            Self::Delete(_) => Self::SUBJECT.child("delete"),
            Self::Reset => Self::SUBJECT.child("reset"),
        }
    }
}

impl Subscribable for TokenCommand {
    const SUBJECT: Subject = RuntimeCommand::SUBJECT.child("token");

    fn subject(&self) -> Subject {
        match self {
            Self::Generate => Self::SUBJECT.child("generate"),
            Self::Revoke(_) => Self::SUBJECT.child("revoke"),
            Self::RevokeAll => Self::SUBJECT.child("revoke-all"),
        }
    }
}

impl Subscribable for SubscriptionCommand {
    const SUBJECT: Subject = RuntimeCommand::SUBJECT.child("subscription");

    fn subject(&self) -> Subject {
        match self {
            Self::Count => Self::SUBJECT.child("count"),
            Self::Info(_) => Self::SUBJECT.child("info"),
            Self::Add(_) => Self::SUBJECT.child("add"),
            Self::Remove(_) => Self::SUBJECT.child("remove"),
            Self::Clear => Self::SUBJECT.child("clear"),
        }
    }
}

impl Subscribable for EnvironmentCommand {
    const SUBJECT: Subject = Command::SUBJECT.child("environment");

    fn subject(&self) -> Subject {
        match self {
            Self::Info => Self::SUBJECT.child("info"),
            Self::Display(_, _) => Self::SUBJECT.child("display"),
            Self::Runtime(command) => command.subject(),
            Self::Fixture(command) => command.subject(),
        }
    }
}

impl Subscribable for EnvironmentRuntimeCommand {
    const SUBJECT: Subject = EnvironmentCommand::SUBJECT.child("runtime");

    fn subject(&self) -> Subject {
        match self {
            Self::Count => Self::SUBJECT.child("count"),
            Self::Info(_) => Self::SUBJECT.child("info"),
        }
    }
}

impl Subscribable for EnvironmentFixtureCommand {
    const SUBJECT: Subject = EnvironmentCommand::SUBJECT.child("fixture");

    fn subject(&self) -> Subject {
        match self {
            Self::Count => Self::SUBJECT.child("count"),
            Self::Info(_) => Self::SUBJECT.child("info"),
        }
    }
}

impl Subscribable for FixtureCommand {
    const SUBJECT: Subject = Command::SUBJECT.child("fixture");

    fn subject(&self) -> Subject {
        match self {
            Self::Info => Self::SUBJECT.child("info"),
            Self::Display(_, _) => Self::SUBJECT.child("display"),
            Self::Source(command) => command.subject(),
            Self::State => Self::SUBJECT.child("state"),
            Self::Transition(_) => Self::SUBJECT.child("transition"),
        }
    }
}

impl Subscribable for FixtureSourceCommand {
    const SUBJECT: Subject = FixtureCommand::SUBJECT.child("source");

    fn subject(&self) -> Subject {
        match self {
            Self::Count => Self::SUBJECT.child("count"),
            Self::Info(_) => Self::SUBJECT.child("info"),
        }
    }
}

impl Subscribable for SourceCommand {
    const SUBJECT: Subject = Command::SUBJECT.child("source");

    fn subject(&self) -> Subject {
        match self {
            Self::Info => Self::SUBJECT.child("info"),
            Self::Display(_, _) => Self::SUBJECT.child("display"),
            Self::Emitter(command) => command.subject(),
            Self::State => Self::SUBJECT.child("state"),
            Self::Transition(_) => Self::SUBJECT.child("transition"),
        }
    }
}

impl Subscribable for SourceEmitterCommand {
    const SUBJECT: Subject = SourceCommand::SUBJECT.child("emitter");

    fn subject(&self) -> Subject {
        match self {
            Self::Count => Self::SUBJECT.child("count"),
            Self::Info(_) => Self::SUBJECT.child("info"),
        }
    }
}

impl Subscribable for EmitterCommand {
    const SUBJECT: Subject = Command::SUBJECT.child("emitter");

    fn subject(&self) -> Subject {
        match self {
            Self::Info => Self::SUBJECT.child("info"),
            Self::FluxSet(_) => Self::SUBJECT.child("flux-set"),
            Self::SpectralData(command) => command.subject(),
            Self::State => Self::SUBJECT.child("state"),
        }
    }
}

impl Subscribable for SpectralDataCommand {
    const SUBJECT: Subject = EmitterCommand::SUBJECT.child("spectral-data");

    fn subject(&self) -> Subject {
        match self {
            Self::Info => Self::SUBJECT.child("info"),
            Self::Sample(_) => Self::SUBJECT.child("sample"),
            Self::SampleBatch(_, _) => Self::SUBJECT.child("sample-batch"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::{Configuration, FixtureState, Flux};
    use alloc::string::ToString;

    /// Lowercase words joined by hyphens.
    fn token(node: &str) -> bool {
        node.split('-')
            .all(|word| !word.is_empty() && word.bytes().all(|b| b.is_ascii_lowercase()))
    }

    fn pattern(pattern: &str) -> Filter {
        Filter::Subject(pattern.try_into().unwrap())
    }

    fn state() -> Event {
        let state = FixtureState::new(Configuration::Blackbody(2700.0), Flux::Relative(0.5));
        Event::Fixture(FixtureEvent::State(state))
    }

    #[test]
    fn every_enum_is_one_token_below_the_enum_holding_it() {
        let nested: [(Subject, &[Subject]); 16] = [
            (
                Event::SUBJECT,
                &[
                    HostEvent::SUBJECT,
                    RuntimeEvent::SUBJECT,
                    EnvironmentEvent::SUBJECT,
                    FixtureEvent::SUBJECT,
                    SourceEvent::SUBJECT,
                    EmitterEvent::SUBJECT,
                ],
            ),
            (
                HostEvent::SUBJECT,
                &[HostFixtureEvent::SUBJECT, NetworkEvent::SUBJECT],
            ),
            (
                RuntimeEvent::SUBJECT,
                &[
                    RuntimeEnvironmentEvent::SUBJECT,
                    SettingEvent::SUBJECT,
                    TokenEvent::SUBJECT,
                    SubscriptionEvent::SUBJECT,
                    GestureEvent::SUBJECT,
                ],
            ),
            (NetworkEvent::SUBJECT, &[NetworkInterfaceEvent::SUBJECT]),
            (
                EnvironmentEvent::SUBJECT,
                &[
                    EnvironmentRuntimeEvent::SUBJECT,
                    EnvironmentFixtureEvent::SUBJECT,
                ],
            ),
            (FixtureEvent::SUBJECT, &[FixtureSourceEvent::SUBJECT]),
            (SourceEvent::SUBJECT, &[SourceEmitterEvent::SUBJECT]),
            (EmitterEvent::SUBJECT, &[SpectralDataEvent::SUBJECT]),
            (
                Command::SUBJECT,
                &[
                    HostCommand::SUBJECT,
                    RuntimeCommand::SUBJECT,
                    EnvironmentCommand::SUBJECT,
                    FixtureCommand::SUBJECT,
                    SourceCommand::SUBJECT,
                    EmitterCommand::SUBJECT,
                ],
            ),
            (
                HostCommand::SUBJECT,
                &[HostFixtureCommand::SUBJECT, NetworkCommand::SUBJECT],
            ),
            (
                RuntimeCommand::SUBJECT,
                &[
                    RuntimeEnvironmentCommand::SUBJECT,
                    SettingCommand::SUBJECT,
                    TokenCommand::SUBJECT,
                    SubscriptionCommand::SUBJECT,
                ],
            ),
            (NetworkCommand::SUBJECT, &[NetworkInterfaceCommand::SUBJECT]),
            (
                EnvironmentCommand::SUBJECT,
                &[
                    EnvironmentRuntimeCommand::SUBJECT,
                    EnvironmentFixtureCommand::SUBJECT,
                ],
            ),
            (FixtureCommand::SUBJECT, &[FixtureSourceCommand::SUBJECT]),
            (SourceCommand::SUBJECT, &[SourceEmitterCommand::SUBJECT]),
            (EmitterCommand::SUBJECT, &[SpectralDataCommand::SUBJECT]),
        ];
        let mut seen = alloc::vec::Vec::new();
        for (parent, subjects) in nested {
            for subject in subjects {
                assert_eq!(subject.parent, Some(&parent), "{subject}");
                assert!(token(subject.node) && !seen.contains(subject), "{subject}");
                assert!(parent.all().matches(*subject));
                seen.push(*subject);
            }
        }
    }

    #[test]
    fn events_spell_out_their_subjects() {
        let count = Event::Host(HostEvent::Fixture(HostFixtureEvent::Count(1)));
        let samples =
            EmitterEvent::SpectralData(SpectralDataEvent::SampleBatch(heapless::Vec::new()));
        let start = RuntimeEvent::Token(TokenEvent::GenerateStart);
        let hold = RuntimeEvent::Gesture(GestureEvent::Hold(2));
        assert!(HostEvent::filter().matches(count.subject()));
        assert!(TokenEvent::filter().matches(start.subject()));
        assert!(GestureEvent::filter().matches(hold.subject()));
        let events = [
            (Event::Internal, "dev.enody.event.internal"),
            (Event::Error(crate::Error::Busy), "dev.enody.event.error"),
            (state(), "dev.enody.event.fixture.state"),
            (Event::Runtime(hold), "dev.enody.event.runtime.gesture.hold"),
            (count, "dev.enody.event.host.fixture.count"),
            (
                Event::Runtime(start),
                "dev.enody.event.runtime.token.generate-start",
            ),
            (
                Event::Emitter(samples),
                "dev.enody.event.emitter.spectral-data.sample-batch",
            ),
        ];
        for (event, spelled) in events {
            let subject = event.subject();
            assert_eq!(subject.to_string(), spelled);
            assert!(token(subject.node) && subject.filter().matches(subject));
            // `all()` adds two bytes, and the longest subject is here.
            assert!(spelled.len() + 2 <= SUBJECT_MAX_LEN);
        }
    }

    #[test]
    fn commands_spell_out_their_subjects() {
        let display =
            FixtureCommand::Display(Configuration::Blackbody(2700.0), Flux::Relative(0.5));
        let add = RuntimeCommand::Subscription(SubscriptionCommand::Add(Event::filter()));
        let batch = EmitterCommand::SpectralData(SpectralDataCommand::SampleBatch(0, 1));
        assert!(FixtureCommand::filter().matches(display.subject()));
        let commands = [
            (Command::Internal, "dev.enody.command.internal"),
            (
                Command::Fixture(display),
                "dev.enody.command.fixture.display",
            ),
            (
                Command::Runtime(add),
                "dev.enody.command.runtime.subscription.add",
            ),
            (
                Command::Emitter(batch),
                "dev.enody.command.emitter.spectral-data.sample-batch",
            ),
        ];
        for (command, spelled) in commands {
            let subject = command.subject();
            assert_eq!(subject.to_string(), spelled);
            assert!(token(subject.node) && subject.filter().matches(subject));
            assert!(!Event::filter().matches(subject));
            // `all()` adds two bytes, and the longest subject is here.
            assert!(spelled.len() + 2 <= SUBJECT_MAX_LEN);
        }
    }

    #[test]
    fn patterns_follow_nats() {
        let subject = state().subject();
        let matches = |text: &str| pattern(text).matches(subject);
        assert!(matches("dev.enody.event.fixture.state"));
        assert!(matches("dev.enody.event.*.state"));
        assert!(matches("dev.enody.event.>"));
        assert!(matches("dev.enody.>"));
        assert!(matches(">"));
        assert!(!matches("dev.enody.event.fixture"));
        assert!(!matches("dev.enody.event.fixture.state.more"));
        assert!(!matches("dev.enody.event.fixture.state.>"));
        assert!(!matches("dev.enody.event.*"));
        assert!(!matches("dev.enody.>.state"));
        assert!(!matches("dev.enody.event.source.state"));
        assert!(!matches(""));
        assert_eq!(FixtureEvent::filter(), pattern("dev.enody.event.fixture.>"));
    }
}
