//! Runtime traits and host-side remote command dispatch.
//!
//! A runtime is the message-passing entry point for a product. Local runtimes
//! implement [`crate::runtime::Runtime`]; host applications generally use
//! `runtime::remote::RemoteRuntime`, which wraps a transport connection and matches
//! command responses by context identifier.

use alloc::boxed::Box;

use crate::{
    host::Host,
    message::{CommandMessage, EventMessage},
};

#[allow(clippy::result_large_err)]
/// Local synchronous runtime trait.
pub trait Runtime {
    /// Executes a command and returns its response event.
    fn execute_command(&mut self, message: CommandMessage) -> Result<EventMessage, crate::Error>;

    /// Handles a command received by the runtime.
    fn handle_command(&mut self, message: CommandMessage) -> Result<(), crate::Error>;

    /// Handles an event received by the runtime.
    fn handle_event(&mut self, message: EventMessage) -> Result<(), crate::Error>;

    /// Returns the host exposed by this runtime.
    fn host(&self) -> Box<dyn Host>;
}

#[cfg(feature = "remote")]
/// Host-side remote runtime dispatcher.
pub mod remote {
    use crate::{
        host::remote::RemoteHost,
        message::{
            Command, CommandMessage, Event, EventMessage, HostCommand, LogLevel, Message,
            RuntimeCommand, RuntimeEvent, SettingCommand, SettingEvent, SettingKey, SettingValue,
            StoredSetting, SubscriptionCommand, SubscriptionEvent, Token, TokenCommand, TokenEvent,
            Version, FIRMWARE_VERSION_MIN,
        },
        subject::Filter,
        Identifier,
    };
    use async_trait::async_trait;

    use std::{
        fmt::Debug,
        sync::{
            atomic::{AtomicBool, Ordering},
            Arc, Mutex, Weak,
        },
    };
    use tokio::sync::{mpsc, Mutex as AsyncMutex};
    use tokio::task::JoinHandle;

    /// Trait for providing message transport to a remote runtime.
    ///
    /// This trait abstracts the connection layer, handling only the transport
    /// concerns: connecting, disconnecting, and sending/receiving messages.
    /// The connection is a naive message shuttler with no command/response logic.
    /// Implementations must handle their own internal synchronization and
    /// release their transport resources when dropped; [`disconnect`](Self::disconnect)
    /// closes the transport eagerly and waits for teardown to finish.
    #[async_trait]
    pub trait RemoteRuntimeConnection: Debug + Send + Sync {
        /// Returns the stable identifier for the remote runtime connection.
        fn identifier(&self) -> Identifier;

        /// Check if the connection is currently active.
        fn is_connected(&self) -> bool;

        /// Establish a connection to the remote runtime.
        async fn connect(&self) -> Result<(), crate::Error>;

        /// Close the connection to the remote runtime.
        async fn disconnect(&self) -> Result<(), crate::Error>;

        /// Send a message to the remote runtime.
        async fn send_message(&self, message: Message) -> Result<(), crate::Error>;

        /// Receive the next message from the remote runtime.
        /// This should block until a message is available or the connection is closed.
        async fn recv_message(&self) -> Result<Message, crate::Error>;
    }

    /// Registration for a pending command awaiting its response.
    #[derive(Debug)]
    struct CommandResponseRegistration {
        context: Identifier,
        response_tx: mpsc::Sender<EventMessage>,
    }

    /// Shared internal state for RemoteRuntime.
    /// This is wrapped in Arc so that all clones share the same state.
    #[derive(Debug)]
    struct RemoteRuntimeInner {
        connection: Arc<dyn RemoteRuntimeConnection>,
        pending_commands: AsyncMutex<Vec<CommandResponseRegistration>>,
        /// Channel for messages that aren't command responses (e.g., unsolicited
        /// events), and the error that ended each connection.
        message_tx: tokio::sync::mpsc::Sender<Result<Message, crate::Error>>,
        message_rx: AsyncMutex<tokio::sync::mpsc::Receiver<Result<Message, crate::Error>>>,
        /// Whether to log incoming Log events using the log crate
        logging_enabled: AtomicBool,
        /// The firmware version the host reported on this connection.
        version: Mutex<Option<Version>>,
        dispatch_task: Mutex<Option<JoinHandle<()>>>,
    }

    impl Drop for RemoteRuntimeInner {
        fn drop(&mut self) {
            if let Some(handle) = self
                .dispatch_task
                .get_mut()
                .unwrap_or_else(|e| e.into_inner())
                .take()
            {
                handle.abort();
            }
        }
    }

    /// A runtime that communicates with remote devices via a connection.
    ///
    /// `RemoteRuntime` wraps a shared connection and provides high-level
    /// operations for interacting with remote runtimes. It implements `Clone`
    /// to allow easy sharing of the connection across multiple remote resources
    /// (hosts, fixtures, sources, emitters).
    ///
    /// The connection stays open while any clone is held, including the clones
    /// inside remote hosts, fixtures, sources and emitters, even after the
    /// environment that found it is dropped. Dropping the last clone cancels
    /// dispatch and releases the connection; call [`disconnect`](Self::disconnect)
    /// to close it eagerly and await teardown.
    ///
    /// The command/response matching logic is handled at this layer, not in the
    /// connection. The connection is just a naive message transport.
    #[derive(Clone, Debug)]
    pub struct RemoteRuntime {
        inner: Arc<RemoteRuntimeInner>,
    }

    impl RemoteRuntime {
        /// Create a new RemoteRuntime wrapping the given connection.
        pub fn new(connection: Box<dyn RemoteRuntimeConnection>) -> Self {
            let (message_tx, message_rx) = tokio::sync::mpsc::channel(64);

            let inner = Arc::new(RemoteRuntimeInner {
                connection: Arc::from(connection),
                pending_commands: AsyncMutex::new(Vec::new()),
                message_tx,
                message_rx: AsyncMutex::new(message_rx),
                logging_enabled: AtomicBool::new(false),
                version: Mutex::new(None),
                dispatch_task: Mutex::new(None),
            });

            Self { inner }
        }

        fn ensure_dispatch_task(inner: &Arc<RemoteRuntimeInner>) {
            let mut task = inner
                .dispatch_task
                .lock()
                .expect("dispatch_task mutex poisoned");
            if task.as_ref().is_some_and(|handle| !handle.is_finished()) {
                return;
            }

            if let Some(handle) = task.take() {
                handle.abort();
            }

            let connection = inner.connection.clone();
            let weak = Arc::downgrade(inner);
            let handle = tokio::spawn(async move {
                Self::message_dispatch_task(connection, weak).await;
            });
            *task = Some(handle);
        }

        async fn stop_dispatch_task(inner: &Arc<RemoteRuntimeInner>) {
            let handle = {
                let mut task = inner
                    .dispatch_task
                    .lock()
                    .expect("dispatch_task mutex poisoned");
                task.take()
            };
            if let Some(handle) = handle {
                handle.abort();
                let _ = handle.await;
            }
        }

        async fn remove_pending_registration(inner: &RemoteRuntimeInner, context: &Identifier) {
            let mut pending = inner.pending_commands.lock().await;
            pending.retain(|registration| registration.context != *context);
        }

        fn forward_unmatched_message(inner: &RemoteRuntimeInner, message: Message) -> bool {
            if let Message::Event(ref event) = message {
                if let Event::Runtime(RuntimeEvent::Log(ref log_event)) = event.event {
                    if inner.logging_enabled.load(Ordering::Relaxed) {
                        match log_event.level {
                            LogLevel::Error => log::error!("{}", log_event.output),
                            LogLevel::Warn => log::warn!("{}", log_event.output),
                            LogLevel::Info => log::info!("{}", log_event.output),
                            LogLevel::Debug => log::debug!("{}", log_event.output),
                            LogLevel::Trace => log::trace!("{}", log_event.output),
                        }
                        return true;
                    }
                }
            }

            match inner.message_tx.try_send(Ok(message)) {
                Ok(_) => true,
                Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                    log::trace!("Unmatched message channel full, dropping message");
                    true
                }
                Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                    log::trace!("Message channel closed, dispatch task ending");
                    false
                }
            }
        }

        async fn message_dispatch_task(
            connection: Arc<dyn RemoteRuntimeConnection>,
            weak: Weak<RemoteRuntimeInner>,
        ) {
            loop {
                let message = connection.recv_message().await;
                let Some(inner) = weak.upgrade() else {
                    break;
                };
                let message = match message {
                    Ok(msg) => msg,
                    Err(e) => {
                        log::trace!("Message dispatch task ending: {:?}", e);
                        let _ = inner.message_tx.try_send(Err(e));
                        break;
                    }
                };

                if let Message::Event(event) = &message {
                    if let Some(context) = event.context {
                        let response_tx = {
                            let mut pending = inner.pending_commands.lock().await;
                            pending.retain(|registration| !registration.response_tx.is_closed());
                            pending
                                .iter()
                                .find(|registration| registration.context == context)
                                .map(|registration| registration.response_tx.clone())
                        };

                        if let Some(response_tx) = response_tx {
                            // Never hold a strong Arc<RemoteRuntimeInner> across an await so
                            // dropping the last RemoteRuntime triggers Drop immediately.
                            drop(inner);
                            if response_tx.send(event.clone()).await.is_ok() {
                                continue;
                            }

                            let Some(inner) = weak.upgrade() else {
                                break;
                            };
                            Self::remove_pending_registration(&inner, &context).await;
                            continue;
                        }
                    }
                }

                if !Self::forward_unmatched_message(&inner, message) {
                    break;
                }
            }
        }

        /// Check if the connection is currently active.
        pub fn is_connected(&self) -> bool {
            self.inner.connection.is_connected()
        }

        /// Establish a connection to the remote runtime.
        pub async fn connect(&self) -> Result<(), crate::Error> {
            // Drain any messages left from connection reuse.
            if let Ok(mut rx) = self.inner.message_rx.try_lock() {
                while rx.try_recv().is_ok() {}
            }
            // The host may have been updated since it was last asked.
            *self.inner.version.lock().unwrap() = None;

            self.inner.connection.connect().await?;
            Self::ensure_dispatch_task(&self.inner);
            Ok(())
        }

        /// Close the connection to the remote runtime.
        pub async fn disconnect(&self) -> Result<(), crate::Error> {
            Self::stop_dispatch_task(&self.inner).await;
            let _ = self.inner.message_tx.try_send(Err(crate::Error::Canceled));
            self.inner.connection.disconnect().await
        }

        /// Enable logging of remote runtime Log events.
        ///
        /// When enabled, incoming `RuntimeEvent::Log` events are automatically
        /// logged using the `log` crate at the appropriate level (error, warn,
        /// info, debug, trace). These events are consumed by the logger and
        /// will not appear in `next_message()`.
        pub fn enable_logging(&self) {
            self.inner.logging_enabled.store(true, Ordering::Relaxed);
        }

        /// Execute a command and wait for its response event.
        ///
        /// Default timeout for a single command attempt.
        const COMMAND_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(500);

        const COMMAND_EVENT_BUFFER: usize = 16;

        /// This method sends a command and blocks until the corresponding
        /// response event is received, matching by context identifier.
        pub async fn execute_command(
            &self,
            command: CommandMessage,
        ) -> Result<EventMessage, crate::Error> {
            self.execute_command_with_timeout(command, Self::COMMAND_TIMEOUT)
                .await
        }

        /// Execute a command with a caller-provided timeout per attempt.
        pub async fn execute_command_with_timeout(
            &self,
            command: CommandMessage,
            timeout: std::time::Duration,
        ) -> Result<EventMessage, crate::Error> {
            self.execute_command_with_timeout_until(command, timeout, |_| true)
                .await
        }

        /// Execute a command and wait until a context-matched event satisfies
        /// `is_terminal`. Intermediate context events are consumed by this wait
        /// and the timeout covers the whole execution window.
        pub async fn execute_command_with_timeout_until<F>(
            &self,
            command: CommandMessage,
            timeout: std::time::Duration,
            mut is_terminal: F,
        ) -> Result<EventMessage, crate::Error>
        where
            F: FnMut(&EventMessage) -> bool,
        {
            self.gate(&command.command).await?;
            let command_debug = format!("{:?}", command.command);
            let context = command.identifier;
            let (response_tx, mut response_rx) = mpsc::channel(Self::COMMAND_EVENT_BUFFER);

            {
                let mut pending = self.inner.pending_commands.lock().await;
                pending.push(CommandResponseRegistration {
                    context,
                    response_tx,
                });
            }

            let start = std::time::Instant::now();
            let deadline = tokio::time::Instant::now() + timeout;
            log::trace!("Sending command {} (context={})", command_debug, context);
            let message = Message::Command(command);
            if let Err(error) = self.inner.connection.send_message(message).await {
                Self::remove_pending_registration(&self.inner, &context).await;
                return Err(error);
            }

            loop {
                match tokio::time::timeout_at(deadline, response_rx.recv()).await {
                    Ok(Some(response)) => {
                        if response.context.as_ref() != Some(&context) {
                            continue;
                        }

                        if let Event::Error(error) = &response.event {
                            Self::remove_pending_registration(&self.inner, &context).await;
                            return Err(error.clone());
                        }

                        if is_terminal(&response) {
                            Self::remove_pending_registration(&self.inner, &context).await;
                            let elapsed = start.elapsed();
                            log::debug!(
                                "Command {} completed in {} ms (context={})",
                                command_debug,
                                (elapsed.as_micros() as f32 / 1000.0),
                                context,
                            );
                            return Ok(response);
                        }

                        log::trace!(
                            "Command {} received intermediate event while waiting (context={})",
                            command_debug,
                            context,
                        );
                    }
                    Ok(None) => {
                        Self::remove_pending_registration(&self.inner, &context).await;
                        return Err(crate::Error::Debug(
                            "command response channel closed".to_string(),
                        ));
                    }
                    Err(_) => {
                        Self::remove_pending_registration(&self.inner, &context).await;
                        log::warn!(
                            "Command {} timed out after {:?} (context={})",
                            command_debug,
                            timeout,
                            context,
                        );
                        return Err(crate::Error::Timeout);
                    }
                }
            }
        }

        /// Send a command message (fire-and-forget).
        pub async fn send_command(&self, command: CommandMessage) -> Result<(), crate::Error> {
            self.gate(&command.command).await?;
            let message = Message::Command(command);
            self.inner.connection.send_message(message).await
        }

        /// Send an event message.
        pub async fn send_event(&self, event: EventMessage) -> Result<(), crate::Error> {
            let message = Message::Event(event);
            self.inner.connection.send_message(message).await
        }

        /// Receive the next unmatched message from the remote runtime.
        /// This returns messages that weren't matched as command responses,
        /// such as the events a subscription pushes. When the connection ends
        /// it returns the error that ended it, or `Canceled` after
        /// [`Self::disconnect`].
        pub async fn next_message(&self) -> Result<Message, crate::Error> {
            let mut rx = self.inner.message_rx.lock().await;
            rx.recv().await.unwrap_or(Err(crate::Error::Busy))
        }

        /// Subscribe this connection to events matching `filter`. They arrive
        /// through [`Self::next_message`] with no context, starting with the
        /// current state when `filter` is the first to match it. Over Wi-Fi
        /// the subscription ends with the connection. Over USB it lasts until
        /// it is unsubscribed or the fixture restarts, so a USB client starts
        /// with [`Self::unsubscribe_all`]. The runtime refuses a filter that
        /// matches nothing it pushes with `Unsupported`, and one it has no
        /// room for with `Busy`.
        pub async fn subscribe(&self, filter: Filter) -> Result<(), crate::Error> {
            match self
                .subscription_event(SubscriptionCommand::Add(filter))
                .await?
            {
                SubscriptionEvent::Add(_) => Ok(()),
                _ => Err(crate::Error::UnexpectedResponse),
            }
        }

        /// Unsubscribe this connection from `filter`, if it was subscribed.
        pub async fn unsubscribe(&self, filter: Filter) -> Result<(), crate::Error> {
            match self
                .subscription_event(SubscriptionCommand::Remove(filter))
                .await?
            {
                SubscriptionEvent::Remove(_) => Ok(()),
                _ => Err(crate::Error::UnexpectedResponse),
            }
        }

        /// Unsubscribe this connection from every filter.
        pub async fn unsubscribe_all(&self) -> Result<(), crate::Error> {
            match self.subscription_event(SubscriptionCommand::Clear).await? {
                SubscriptionEvent::Clear => Ok(()),
                _ => Err(crate::Error::UnexpectedResponse),
            }
        }

        /// This connection's subscribed filters, oldest first.
        pub async fn subscriptions(&self) -> Result<Vec<Filter>, crate::Error> {
            let count = match self.subscription_event(SubscriptionCommand::Count).await? {
                SubscriptionEvent::Count(count) => count,
                _ => return Err(crate::Error::UnexpectedResponse),
            };
            let mut filters = Vec::with_capacity(count as usize);
            for index in 0..count {
                match self
                    .subscription_event(SubscriptionCommand::Info(index))
                    .await?
                {
                    SubscriptionEvent::Info(filter) => filters.push(filter),
                    _ => return Err(crate::Error::UnexpectedResponse),
                }
            }
            Ok(filters)
        }

        async fn subscription_event(
            &self,
            command: SubscriptionCommand,
        ) -> Result<SubscriptionEvent, crate::Error> {
            match self
                .runtime_event(RuntimeCommand::Subscription(command))
                .await?
            {
                RuntimeEvent::Subscription(event) => Ok(event),
                _ => Err(crate::Error::UnexpectedResponse),
            }
        }

        async fn runtime_event(
            &self,
            command: RuntimeCommand,
        ) -> Result<RuntimeEvent, crate::Error> {
            let command = CommandMessage::root(Command::Runtime(command), None);
            match self.execute_command(command).await?.event {
                Event::Runtime(event) => Ok(event),
                _ => Err(crate::Error::UnexpectedResponse),
            }
        }

        /// Create a RemoteHost by querying the device for its host information.
        ///
        /// Every firmware answers this the same way, so unlike any other command
        /// it also reaches firmware older than [`FIRMWARE_VERSION_MIN`], to tell
        /// such a host apart and update it.
        pub async fn host(&self) -> Result<RemoteHost, crate::Error> {
            let host = RemoteHost::from_runtime(self.clone()).await?;
            *self.inner.version.lock().unwrap() = Some(host.version());
            Ok(host)
        }

        /// Older firmware numbers its commands differently and would misread
        /// them, so every command but [`HostCommand::Info`] waits until the host
        /// has said it runs [`FIRMWARE_VERSION_MIN`] or newer.
        async fn gate(&self, command: &Command) -> Result<(), crate::Error> {
            match command {
                Command::Host(HostCommand::Info) => Ok(()),
                _ => self.supported().await,
            }
        }

        /// Fails with [`crate::Error::Outdated`] unless the host runs firmware
        /// this SDK speaks to. Asks once per connection.
        async fn supported(&self) -> Result<(), crate::Error> {
            let known = self.inner.version.lock().unwrap().clone();
            let version = match known {
                Some(version) => version,
                // Boxed: making the host comes back through this gate.
                None => Box::pin(self.host()).await?.version(),
            };
            match version < FIRMWARE_VERSION_MIN {
                true => Err(crate::Error::Outdated(version)),
                false => Ok(()),
            }
        }

        /// Generate and return a new WiFi authentication token.
        ///
        /// This is intended for use over a trusted connection, such as USB.
        /// Fails with [`crate::Error::TokenLimit`] when every token slot on
        /// the host is taken.
        pub async fn generate_token(&self) -> Result<Token, crate::Error> {
            let command = Command::Runtime(RuntimeCommand::Token(TokenCommand::Generate));
            let message = self
                .execute_command_with_timeout_until(
                    CommandMessage::root(command, None),
                    std::time::Duration::from_secs(10),
                    |message| {
                        matches!(
                            message.event,
                            Event::Runtime(RuntimeEvent::Token(TokenEvent::Generated(_)))
                        )
                    },
                )
                .await?;
            match message.event {
                Event::Runtime(RuntimeEvent::Token(TokenEvent::Generated(token))) => Ok(token),
                _ => Err(crate::Error::UnexpectedResponse),
            }
        }

        /// Revoking writes the host's flash, which can outlast
        /// [`Self::COMMAND_TIMEOUT`].
        const TOKEN_REVOKE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

        /// Revoke the WiFi token with `key_id`, freeing its slot on the host.
        ///
        /// Hosts take this over USB only and refuse it over WiFi with
        /// [`crate::Error::Permission`]. A key id the host does not hold
        /// fails with [`crate::Error::Unknown`].
        pub async fn revoke_token(&self, key_id: &str) -> Result<(), crate::Error> {
            let key_id = key_id.try_into().map_err(|_| crate::Error::Argument)?;
            match self.revoke(TokenCommand::Revoke(key_id)).await? {
                TokenEvent::Revoked(_) => Ok(()),
                _ => Err(crate::Error::UnexpectedResponse),
            }
        }

        /// Revoke every WiFi token on the host, so every client paired over
        /// WiFi needs a new token. Over USB only, like [`Self::revoke_token`].
        pub async fn revoke_all_tokens(&self) -> Result<(), crate::Error> {
            match self.revoke(TokenCommand::RevokeAll).await? {
                TokenEvent::RevokedAll => Ok(()),
                _ => Err(crate::Error::UnexpectedResponse),
            }
        }

        async fn revoke(&self, command: TokenCommand) -> Result<TokenEvent, crate::Error> {
            let command = Command::Runtime(RuntimeCommand::Token(command));
            let message = self
                .execute_command_with_timeout(
                    CommandMessage::root(command, None),
                    Self::TOKEN_REVOKE_TIMEOUT,
                )
                .await?;
            match message.event {
                Event::Runtime(RuntimeEvent::Token(event)) => Ok(event),
                _ => Err(crate::Error::UnexpectedResponse),
            }
        }

        /// Read and deserialize a public stored setting.
        ///
        /// Private settings return [`crate::Error::Permission`], and missing
        /// settings return [`crate::Error::InsufficientData`].
        pub async fn setting_get<Value>(&self, key: &str) -> Result<Value, crate::Error>
        where
            Value: serde::de::DeserializeOwned,
        {
            let key = SettingKey::try_from(key).map_err(|_| crate::Error::Argument)?;
            match self.setting_event(SettingCommand::Get(key)).await? {
                SettingEvent::Get(_, StoredSetting::Missing) => Err(crate::Error::InsufficientData),
                SettingEvent::Get(_, StoredSetting::Private) => Err(crate::Error::Permission),
                SettingEvent::Get(_, StoredSetting::Public(bytes)) => {
                    let value = postcard::from_bytes(bytes.as_slice())
                        .map_err(|_| crate::Error::Serialization)?;
                    Ok(value)
                }
                _ => Err(crate::Error::UnexpectedResponse),
            }
        }

        /// Serialize and store a setting value.
        pub async fn setting_set<Value>(&self, key: &str, value: Value) -> Result<(), crate::Error>
        where
            Value: serde::Serialize,
        {
            let key = SettingKey::try_from(key).map_err(|_| crate::Error::Argument)?;
            let bytes = postcard::to_allocvec(&value).map_err(|_| crate::Error::Serialization)?;
            let setting_value =
                SettingValue::from_slice(&bytes).map_err(|_| crate::Error::Serialization)?;
            match self
                .setting_event(SettingCommand::Set(key, setting_value))
                .await?
            {
                SettingEvent::Set(_) => Ok(()),
                _ => Err(crate::Error::UnexpectedResponse),
            }
        }

        /// Delete a stored setting by key.
        pub async fn setting_delete(&self, key: &str) -> Result<(), crate::Error> {
            let key = SettingKey::try_from(key).map_err(|_| crate::Error::Argument)?;
            match self.setting_event(SettingCommand::Delete(key)).await? {
                SettingEvent::Delete(_) => Ok(()),
                _ => Err(crate::Error::UnexpectedResponse),
            }
        }

        async fn setting_event(
            &self,
            command: SettingCommand,
        ) -> Result<SettingEvent, crate::Error> {
            match self.runtime_event(RuntimeCommand::Setting(command)).await? {
                RuntimeEvent::Setting(event) => Ok(event),
                _ => Err(crate::Error::UnexpectedResponse),
            }
        }

        /// Get a reference to the underlying connection.
        pub fn connection(&self) -> Arc<dyn RemoteRuntimeConnection> {
            self.inner.connection.clone()
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::{
            message::{
                Configuration, FixtureCommand, FixtureEvent, FixtureState, Flux, HostEvent,
                HostInfo,
            },
            subject::Subscribable,
        };

        /// The one event [`Pusher`] pushes.
        fn pushed() -> Event {
            let state = FixtureState::new(Configuration::Blackbody(2700.0), Flux::Relative(0.5));
            Event::Fixture(FixtureEvent::State(state))
        }

        fn pattern(pattern: &str) -> Filter {
            Filter::Subject(pattern.try_into().unwrap())
        }

        /// A runtime that pushes fixture state: it keeps every filter that
        /// matches it, and pushes one state when its first filter arrives.
        #[derive(Debug)]
        struct Pusher {
            version: Version,
            filters: Mutex<Vec<Filter>>,
            outbox: mpsc::UnboundedSender<Result<Message, crate::Error>>,
            inbox: AsyncMutex<mpsc::UnboundedReceiver<Result<Message, crate::Error>>>,
        }

        #[async_trait]
        impl RemoteRuntimeConnection for Pusher {
            fn identifier(&self) -> Identifier {
                Identifier::nil()
            }

            fn is_connected(&self) -> bool {
                true
            }

            async fn connect(&self) -> Result<(), crate::Error> {
                Ok(())
            }

            async fn disconnect(&self) -> Result<(), crate::Error> {
                Ok(())
            }

            async fn send_message(&self, message: Message) -> Result<(), crate::Error> {
                let Message::Command(command) = message else {
                    return Err(crate::Error::Argument);
                };
                if let Command::Host(HostCommand::Info) = command.command {
                    let info = HostInfo {
                        version: self.version.clone(),
                        identifier: Identifier::nil(),
                    };
                    let answer =
                        EventMessage::response_to(&command, Event::Host(HostEvent::Info(info)));
                    let _ = self.outbox.send(Ok(Message::Event(answer)));
                    return Ok(());
                }
                let Command::Runtime(RuntimeCommand::Subscription(subscription)) = &command.command
                else {
                    return Err(crate::Error::Argument);
                };
                let mut filters = self.filters.lock().unwrap();
                let first = filters.is_empty();
                let answer = match subscription {
                    SubscriptionCommand::Add(filter) if !filter.matches(pushed().subject()) => {
                        Err(crate::Error::Unsupported)
                    }
                    SubscriptionCommand::Add(filter) => {
                        if !filters.contains(filter) {
                            filters.push(filter.clone());
                        }
                        Ok(SubscriptionEvent::Add(filter.clone()))
                    }
                    SubscriptionCommand::Remove(filter) => {
                        filters.retain(|held| held != filter);
                        Ok(SubscriptionEvent::Remove(filter.clone()))
                    }
                    SubscriptionCommand::Clear => {
                        filters.clear();
                        Ok(SubscriptionEvent::Clear)
                    }
                    SubscriptionCommand::Count => {
                        Ok(SubscriptionEvent::Count(filters.len() as u32))
                    }
                    SubscriptionCommand::Info(index) => filters
                        .get(*index as usize)
                        .map(|filter| SubscriptionEvent::Info(filter.clone()))
                        .ok_or(crate::Error::Argument),
                };
                let answer = answer.map_or_else(Event::Error, |event| {
                    Event::Runtime(RuntimeEvent::Subscription(event))
                });
                let answer = EventMessage::response_to(&command, answer);
                let _ = self.outbox.send(Ok(Message::Event(answer)));

                if first && !filters.is_empty() {
                    let push = EventMessage {
                        identifier: uuid::Uuid::new_v4(),
                        context: None,
                        resource: None,
                        event: pushed(),
                    };
                    let _ = self.outbox.send(Ok(Message::Event(push)));
                }
                Ok(())
            }

            async fn recv_message(&self) -> Result<Message, crate::Error> {
                self.inbox
                    .lock()
                    .await
                    .recv()
                    .await
                    .unwrap_or(Err(crate::Error::Busy))
            }
        }

        #[tokio::test]
        async fn subscriptions_add_up_and_push_until_the_connection_ends() {
            let (outbox, inbox) = mpsc::unbounded_channel();
            let end = outbox.clone();
            let runtime = RemoteRuntime::new(Box::new(Pusher {
                version: FIRMWARE_VERSION_MIN,
                filters: Default::default(),
                outbox,
                inbox: AsyncMutex::new(inbox),
            }));
            runtime.connect().await.unwrap();
            let (state, fixture) = (pushed().subject().filter(), FixtureEvent::filter());

            runtime.subscribe(state.clone()).await.unwrap();
            let Message::Event(push) = runtime.next_message().await.unwrap() else {
                panic!("not an event");
            };
            assert_eq!(
                push.event.subject().to_string(),
                "dev.enody.event.fixture.state"
            );
            let log = runtime
                .subscribe(pattern("dev.enody.event.runtime.log"))
                .await;
            assert!(matches!(log, Err(crate::Error::Unsupported)));

            runtime.subscribe(fixture.clone()).await.unwrap();
            let both = runtime.subscriptions().await.unwrap();
            assert_eq!(both.as_slice(), [state.clone(), fixture.clone()]);
            runtime.unsubscribe(state).await.unwrap();
            assert_eq!(runtime.subscriptions().await.unwrap().as_slice(), [fixture]);
            runtime.unsubscribe_all().await.unwrap();
            assert!(runtime.subscriptions().await.unwrap().is_empty());

            end.send(Err(crate::Error::Timeout)).unwrap();
            assert!(matches!(
                runtime.next_message().await,
                Err(crate::Error::Timeout)
            ));
        }

        /// A host on current firmware that holds one WiFi token, `held`, and
        /// revokes tokens as the firmware does over USB.
        #[derive(Debug)]
        struct Slots {
            outbox: mpsc::UnboundedSender<Result<Message, crate::Error>>,
            inbox: AsyncMutex<mpsc::UnboundedReceiver<Result<Message, crate::Error>>>,
        }

        #[async_trait]
        impl RemoteRuntimeConnection for Slots {
            fn identifier(&self) -> Identifier {
                Identifier::nil()
            }

            fn is_connected(&self) -> bool {
                true
            }

            async fn connect(&self) -> Result<(), crate::Error> {
                Ok(())
            }

            async fn disconnect(&self) -> Result<(), crate::Error> {
                Ok(())
            }

            async fn send_message(&self, message: Message) -> Result<(), crate::Error> {
                let Message::Command(command) = message else {
                    return Err(crate::Error::Argument);
                };
                let answer = match &command.command {
                    Command::Host(HostCommand::Info) => Event::Host(HostEvent::Info(HostInfo {
                        version: FIRMWARE_VERSION_MIN,
                        identifier: Identifier::nil(),
                    })),
                    Command::Runtime(RuntimeCommand::Token(TokenCommand::Revoke(key)))
                        if key == "held" =>
                    {
                        Event::Runtime(RuntimeEvent::Token(TokenEvent::Revoked(key.clone())))
                    }
                    Command::Runtime(RuntimeCommand::Token(TokenCommand::Revoke(_))) => {
                        Event::Error(crate::Error::Unknown)
                    }
                    Command::Runtime(RuntimeCommand::Token(TokenCommand::RevokeAll)) => {
                        Event::Runtime(RuntimeEvent::Token(TokenEvent::RevokedAll))
                    }
                    _ => Event::Error(crate::Error::Unsupported),
                };
                let answer = EventMessage::response_to(&command, answer);
                let _ = self.outbox.send(Ok(Message::Event(answer)));
                Ok(())
            }

            async fn recv_message(&self) -> Result<Message, crate::Error> {
                self.inbox
                    .lock()
                    .await
                    .recv()
                    .await
                    .unwrap_or(Err(crate::Error::Busy))
            }
        }

        #[tokio::test]
        async fn tokens_are_revoked_by_key_id_or_all_at_once() {
            let (outbox, inbox) = mpsc::unbounded_channel();
            let runtime = RemoteRuntime::new(Box::new(Slots {
                outbox,
                inbox: AsyncMutex::new(inbox),
            }));
            runtime.connect().await.unwrap();

            runtime.revoke_token("held").await.unwrap();
            let other = runtime.revoke_token("other").await;
            assert!(matches!(other, Err(crate::Error::Unknown)));
            let long = "k".repeat(crate::message::TOKEN_STRING_MAX_LEN + 1);
            let too_long = runtime.revoke_token(&long).await;
            assert!(matches!(too_long, Err(crate::Error::Argument)));
            runtime.revoke_all_tokens().await.unwrap();
        }

        #[tokio::test]
        async fn older_firmware_is_refused_but_still_identified() {
            let (outbox, inbox) = mpsc::unbounded_channel();
            let runtime = RemoteRuntime::new(Box::new(Pusher {
                version: Version::new(0, 2, 5),
                filters: Default::default(),
                outbox,
                inbox: AsyncMutex::new(inbox),
            }));
            runtime.connect().await.unwrap();
            let old = |result| matches!(result, Err(crate::Error::Outdated(v)) if v == Version::new(0, 2, 5));

            assert!(old(runtime.subscribe(FixtureEvent::filter()).await));
            assert!(old(runtime.generate_token().await.map(|_| ())));
            let state = CommandMessage::root(Command::Fixture(FixtureCommand::State), None);
            assert!(old(runtime.execute_command(state).await.map(|_| ())));
            let host = runtime.host().await.unwrap();
            assert_eq!(host.version(), Version::new(0, 2, 5));
            assert!(old(host.fixtures().await.map(|_| ())));
        }

        #[derive(Debug)]
        struct Link(Arc<AtomicBool>);

        impl Drop for Link {
            fn drop(&mut self) {
                self.0.store(false, Ordering::SeqCst);
            }
        }

        #[async_trait]
        impl RemoteRuntimeConnection for Link {
            fn identifier(&self) -> Identifier {
                Identifier::nil()
            }

            fn is_connected(&self) -> bool {
                self.0.load(Ordering::SeqCst)
            }

            async fn connect(&self) -> Result<(), crate::Error> {
                self.0.store(true, Ordering::SeqCst);
                Ok(())
            }

            async fn disconnect(&self) -> Result<(), crate::Error> {
                self.0.store(false, Ordering::SeqCst);
                Ok(())
            }

            async fn send_message(&self, _message: Message) -> Result<(), crate::Error> {
                Ok(())
            }

            async fn recv_message(&self) -> Result<Message, crate::Error> {
                std::future::pending().await
            }
        }

        async fn linked() -> (RemoteRuntime, Arc<AtomicBool>) {
            let open = Arc::new(AtomicBool::new(false));
            let runtime = RemoteRuntime::new(Box::new(Link(open.clone())));
            runtime.connect().await.unwrap();
            (runtime, open)
        }

        async fn wait_closed(open: &AtomicBool) {
            let closed = async {
                while open.load(Ordering::SeqCst) {
                    tokio::task::yield_now().await;
                }
            };
            tokio::time::timeout(std::time::Duration::from_secs(1), closed)
                .await
                .unwrap();
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn a_held_clone_keeps_the_connection_open() {
            let (runtime, open) = linked().await;
            let held = runtime.clone();
            drop(runtime);
            assert!(held.is_connected());
            drop(held);
            wait_closed(&open).await;
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn the_last_clone_releases_the_connection_from_any_thread() {
            let (runtime, open) = linked().await;
            tokio::spawn(async move { drop(runtime) }).await.unwrap();
            wait_closed(&open).await;

            let (runtime, open) = linked().await;
            std::thread::spawn(move || drop(runtime)).join().unwrap();
            wait_closed(&open).await;
        }

        #[tokio::test]
        async fn a_current_thread_runtime_releases_the_last_clone_once_it_runs() {
            let (runtime, open) = linked().await;
            drop(runtime);
            wait_closed(&open).await;
        }
    }
}
