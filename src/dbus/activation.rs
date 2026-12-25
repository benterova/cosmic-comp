// SPDX-License-Identifier: GPL-3.0-only

//! Tells the home screen and the pull-down of the tablet mode what to do.
//!
//! Both are always running, and their programs do nothing but pass a word on to the running one.
//! A swipe does not have to wait for a program to start, so the compositor says it itself.

use super::DBusState;
use crate::{shell::home, state::State};
use calloop::timer::{TimeoutAction, Timer};
use std::{
    collections::{HashMap, VecDeque},
    time::Duration,
};
use zbus::{
    Connection, Proxy, Variant,
    proxy::{CacheProperties, MethodFlags},
};

const HOME: &str = "io.github.cosmic_ext.TabletHome";
const SHADE: &str = "io.github.cosmic_ext.TabletShade";
/// How long a program that had to be started gets before it is told more
const START: Duration = Duration::from_millis(1500);

/// What a command would tell the application that is already running
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Activation {
    app: &'static str,
    /// Without one, the pull-down opens or closes.
    action: Option<&'static str>,
}

impl Activation {
    /// `None` if the command has to be run.
    pub fn of_command(command: &str) -> Option<Activation> {
        let (app, action) = match command {
            home::RESET => (HOME, Some("home")),
            home::SHOW_APPS => (HOME, Some("apps")),
            "cosmic-ext-tablet-shade" => (SHADE, None),
            "cosmic-ext-tablet-shade open" => (SHADE, Some("open")),
            "cosmic-ext-tablet-shade close" => (SHADE, Some("close")),
            _ => return None,
        };
        Some(Activation { app, action })
    }

    /// The home screen has no use for an activation token.
    pub fn needs_token(&self) -> bool {
        self.app != HOME
    }

    /// Returns when the application has got it. An application that does not run is not started.
    async fn send(&self, conn: &Connection, token: Option<&str>) -> zbus::Result<()> {
        let proxy: Proxy<'_> = zbus::proxy::Builder::new(conn)
            .destination(self.app)
            .path(format!("/{}", self.app.replace('.', "/")))
            .interface("org.freedesktop.DbusActivation")
            .cache_properties(CacheProperties::No)
            .build()
            .await?;
        let mut data = HashMap::<&str, Variant<'_>>::new();
        if let Some(token) = token {
            data.insert("activation-token", token.into());
            data.insert("desktop-startup-id", token.into());
        }
        let flags = MethodFlags::NO_AUTO_START;
        let _: Option<()> = match self.action {
            Some(action) => {
                let body = (action, Vec::<&str>::new(), data);
                proxy
                    .call_with_flags("ActivateAction", flags, &body)
                    .await?
            }
            None => proxy.call_with_flags("Activate", flags, &(data,)).await?,
        };
        Ok(())
    }
}

#[derive(Debug)]
struct Call {
    activation: Activation,
    token: Option<String>,
    /// Does the same if the application cannot be reached
    command: String,
}

/// What each application still has to be told. One that is being told something has an entry.
#[derive(Debug, Default)]
pub struct Queues(HashMap<&'static str, VecDeque<Call>>);

impl Queues {
    /// Returns `true` if nobody takes care of the queue yet.
    fn push(&mut self, call: Call) -> bool {
        let app = call.activation.app;
        let is_idle = !self.0.contains_key(app);
        self.0.entry(app).or_default().push_back(call);
        is_idle
    }

    fn next(&mut self, app: &'static str) -> Option<Call> {
        let call = self.0.get_mut(app)?.pop_front();
        if call.is_none() {
            self.0.remove(app);
        }
        call
    }
}

impl DBusState {
    /// Tell a running application, or run `command` if there is none. An application hears of
    /// everything in the right order, because the pull-down opens and closes with the same word.
    pub fn activate(&self, activation: Activation, token: Option<String>, command: String) {
        let call = Call {
            activation,
            token,
            command,
        };
        if self.0.activations.borrow_mut().push(call) {
            self.tell(activation.app);
        }
    }

    fn tell(&self, app: &'static str) {
        let state = self.clone();
        self.spawn(async move {
            loop {
                let Some(call) = state.0.activations.borrow_mut().next(app) else {
                    return;
                };
                let result = match state.session_conn().await {
                    Ok(conn) => call.activation.send(conn, call.token.as_deref()).await,
                    Err(err) => Err(err),
                };
                // Only an error counts. One that is slow would get it twice.
                if let Err(err) = result {
                    tracing::debug!(?err, "Running \"{}\" instead", call.command);
                    state.run_instead(app, call.command);
                    return;
                }
            }
        });
    }

    fn run_instead(&self, app: &'static str, command: String) {
        let evlh = &self.0.evlh;
        evlh.insert_idle(move |state: &mut State| state.spawn_program(command));
        let rest = self.clone();
        let timer = evlh.insert_source(Timer::from_duration(START), move |_, _, _| {
            rest.tell(app);
            TimeoutAction::Drop
        });
        if timer.is_err() {
            self.tell(app);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader},
        process::{Child, Command, Stdio},
        sync::{Arc, Mutex},
    };
    use zbus::connection::Builder;

    fn call(command: &str) -> Call {
        Call {
            activation: Activation::of_command(command).unwrap(),
            token: None,
            command: command.into(),
        }
    }

    #[test]
    fn only_the_exact_commands_are_replaced() {
        let of = |command| Activation::of_command(command).map(|it| (it.app, it.action));
        assert_eq!(
            of("cosmic-ext-tablet-home home"),
            Some((HOME, Some("home")))
        );
        assert_eq!(
            of("cosmic-ext-tablet-home apps"),
            Some((HOME, Some("apps")))
        );
        assert_eq!(of("cosmic-ext-tablet-shade"), Some((SHADE, None)));
        assert_eq!(
            of("cosmic-ext-tablet-shade close"),
            Some((SHADE, Some("close")))
        );
        for command in [
            "",
            "cosmic-ext-tablet-home",
            "cosmic-ext-tablet-shade --panel",
            "cosmic-ext-tablet-shade; true",
            "cosmic-launcher",
        ] {
            assert_eq!(of(command), None);
        }
    }

    #[test]
    fn one_after_the_other_for_each_application() {
        let mut queues = Queues::default();
        assert!(queues.push(call("cosmic-ext-tablet-shade open")));
        assert!(!queues.push(call("cosmic-ext-tablet-shade")));
        // The other one does not wait for it.
        assert!(queues.push(call(home::RESET)));
        assert_eq!(queues.next(SHADE).unwrap().activation.action, Some("open"));
        // Still busy with the first one
        assert!(!queues.push(call("cosmic-ext-tablet-shade close")));
        assert_eq!(queues.next(SHADE).unwrap().activation.action, None);
        assert_eq!(queues.next(SHADE).unwrap().activation.action, Some("close"));
        assert!(queues.next(SHADE).is_none());
        assert!(queues.push(call("cosmic-ext-tablet-shade")));
    }

    type Heard = Arc<Mutex<Vec<(Option<String>, Option<String>)>>>;

    /// The same interface as in libcosmic
    struct App(Heard);

    fn token(data: &HashMap<&str, Variant<'_>>) -> Option<String> {
        match data.get("activation-token") {
            Some(Variant::Str(token)) => Some(token.to_string()),
            _ => None,
        }
    }

    #[zbus::interface(name = "org.freedesktop.DbusActivation")]
    impl App {
        fn activate(&self, platform_data: HashMap<&str, Variant<'_>>) {
            self.0.lock().unwrap().push((None, token(&platform_data)));
        }

        fn activate_action(
            &self,
            action_name: &str,
            _parameter: Vec<&str>,
            platform_data: HashMap<&str, Variant<'_>>,
        ) {
            let heard = (Some(action_name.into()), token(&platform_data));
            self.0.lock().unwrap().push(heard);
        }
    }

    /// A bus of its own, so that nothing of the session is touched
    struct Bus(Child, String);

    impl Bus {
        /// `None` where there is no D-Bus
        fn start() -> Option<Bus> {
            let mut daemon = Command::new("dbus-daemon")
                .args(["--session", "--nofork", "--print-address=1"])
                .stdout(Stdio::piped())
                .spawn()
                .ok()?;
            let mut address = String::new();
            BufReader::new(daemon.stdout.take()?)
                .read_line(&mut address)
                .ok()?;
            Some(Bus(daemon, address.trim().to_owned()))
        }
    }

    impl Drop for Bus {
        fn drop(&mut self) {
            _ = self.0.kill();
            _ = self.0.wait();
        }
    }

    #[test]
    fn a_running_application_is_told() {
        let Some(bus) = Bus::start() else {
            return;
        };
        let heard = Heard::default();
        zbus::block_on(async {
            let _app = Builder::address(bus.1.as_str())
                .serve_at("/io/github/cosmic_ext/TabletShade", App(heard.clone()))
                .name(SHADE)
                .build()
                .await
                .unwrap();
            let us = Builder::address(bus.1.as_str()).build().await.unwrap();
            let toggle = Activation::of_command("cosmic-ext-tablet-shade").unwrap();
            toggle.send(&us, Some("abc")).await.unwrap();
            let close = Activation::of_command("cosmic-ext-tablet-shade close").unwrap();
            close.send(&us, None).await.unwrap();
            // This one does not run.
            let home = Activation::of_command(home::RESET).unwrap();
            assert!(home.send(&us, None).await.is_err());
        });
        let expected = [
            (None, Some("abc".to_owned())),
            (Some("close".to_owned()), None),
        ];
        assert_eq!(*heard.lock().unwrap(), expected);
    }
}
