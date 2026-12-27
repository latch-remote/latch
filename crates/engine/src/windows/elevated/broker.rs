//! Session selection and pipe peer checks. Kept independent of Win32 so
//! every test runner can exercise the broker with simulated process lists.
use anyhow::{ensure, Result};
use std::collections::{BTreeMap, BTreeSet};

pub(super) const MEDIUM: u32 = 0x2000;
const HIGH: u32 = 0x3000;
pub(super) const SYSTEM_SID: &str = "S-1-5-18";
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Role {
    Broker,
    Agent,
    User,
}
pub(super) fn role_of(sid: &str, session: u32) -> Role {
    match (sid == SYSTEM_SID, session) {
        (true, 0) => Role::Broker,
        (true, _) => Role::Agent,
        (false, _) => Role::User,
    }
}
/// Whether `sid` has the form of a local or domain account
/// (`S-1-5-21-…`) or a Microsoft Entra one (`S-1-12-1-…`). Setup also checks the
/// SID against the user token of a running host.
pub fn is_user_sid(sid: &str) -> bool {
    let Some(rest) = sid
        .strip_prefix("S-1-5-21-")
        .or_else(|| sid.strip_prefix("S-1-12-1-"))
    else {
        return false;
    };
    let mut parts = rest.split('-');
    (0..4).all(|_| {
        parts.next().is_some_and(|p| {
            p.len() <= 10 && p.bytes().all(|b| b.is_ascii_digit()) && p.parse::<u32>().is_ok()
        })
    }) && parts.next().is_none()
}

/// Who a process runs as, from its token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Identity {
    pub(super) sid: String,
    pub(super) session: u32,
    pub(super) integrity: u32,
}
/// Who serves the input pipe, as far as the host trusts it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Server {
    /// The SYSTEM agent: input, Ctrl+Alt+Delete and frames.
    System,
    /// An older setup's helper, elevated as this very user: input only.
    ElevatedUser,
}

/// Whether the host may talk to a pipe server running as `server`: SYSTEM
/// in the host's own session, or this same user elevated. Anything else (a
/// copy of the helper that a user started, another user's process, a
/// process in another session) is refused before it receives anything.
pub(super) fn judge_server(server: &Identity, own_sid: &str, own_session: u32) -> Result<Server> {
    ensure!(
        own_session != 0 && is_user_sid(own_sid),
        "the host needs a signed-in user"
    );
    ensure!(
        server.session == own_session,
        "the input pipe's server runs in session {}, not this one ({own_session})",
        server.session
    );
    if server.sid == SYSTEM_SID {
        return Ok(Server::System);
    }
    ensure!(
        server.sid == own_sid,
        "the input pipe's server runs as {}, neither SYSTEM nor this user",
        server.sid
    );
    ensure!(
        server.integrity >= HIGH,
        "the input pipe's server runs as this user but not elevated"
    );
    Ok(Server::ElevatedUser)
}

/// Whether the helper serves a client running as `client`: the approved
/// user in the helper's own session.
pub(super) fn judge_client(client: &Identity, approved: &str, session: u32) -> Result<()> {
    ensure!(
        session != 0 && is_user_sid(approved),
        "the helper needs an approved user session"
    );
    ensure!(
        client.session == session,
        "client in session {}",
        client.session
    );
    ensure!(
        client.sid == approved,
        "client runs as {}, not the approved user",
        client.sid
    );
    Ok(())
}

/// A running copy of the recorded host: its session and user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Host {
    pub(super) session: u32,
    pub(super) sid: String,
}

/// The sessions the broker starts an agent in: those where the approved
/// user runs the host. Another account's copy of the same path (a shared
/// PC, a folder every user can write to) never gets one.
pub(super) fn approved_sessions(hosts: &[Host], approved: &str) -> Vec<u32> {
    let mut sessions: Vec<u32> = hosts
        .iter()
        .filter(|h| h.sid == approved && h.session != 0)
        .map(|h| h.session)
        .collect();
    sessions.sort_unstable();
    sessions.dedup();
    sessions
}

/// The sessions where an agent already runs: SYSTEM, outside session 0,
/// in `processes` (those running the helper's own executable).
pub(super) fn agent_sessions(processes: &[Host]) -> Vec<u32> {
    processes
        .iter()
        .filter(|p| p.sid == SYSTEM_SID && p.session != 0)
        .map(|p| p.session)
        .collect()
}

/// The broker's agents, by session (`A`: a process handle; anything in
/// tests).
#[derive(Debug)]
pub(super) struct Roster<A> {
    /// The agents this broker started that still run.
    running: BTreeMap<u32, A>,
    /// Sessions left alone until a host rings the wake event: their agent
    /// ended (idle, or it could not start), or one this broker did not
    /// start serves them. So an agent that went idle is not started again
    /// and again while another session streams.
    quiet: BTreeSet<u32>,
    /// No wake event: no host could reach this broker while it runs, so it
    /// starts what is needed and exits, and the next host that wants an
    /// agent starts the task again.
    unwakeable: bool,
}
impl<A> Roster<A> {
    pub(super) fn new(unwakeable: bool) -> Self {
        Self {
            running: BTreeMap::new(),
            quiet: BTreeSet::new(),
            unwakeable,
        }
    }
    /// One pass: lets go of the agents that ended, starts one in each
    /// `approved` session that has none and is not quiet, and says whether
    /// the broker keeps running. `serving` lists the sessions where an
    /// agent runs already, asked only when one would be started. Ended
    /// agents are let go before anything starts, so the pass that sees the
    /// last one end exits instead of starting it again.
    pub(super) fn pass(
        &mut self,
        alive: impl Fn(&A) -> bool,
        approved: &[u32],
        serving: impl FnOnce() -> Vec<u32>,
        mut start: impl FnMut(u32) -> Result<A>,
    ) -> bool {
        let quiet = &mut self.quiet;
        self.running.retain(|&session, agent| {
            let alive = alive(agent);
            if !alive {
                quiet.insert(session);
            }
            alive
        });
        let mut wanted: Vec<u32> = approved
            .iter()
            .copied()
            .filter(|s| !self.running.contains_key(s) && !self.quiet.contains(s))
            .collect();
        if !wanted.is_empty() {
            let serving = serving();
            wanted.retain(|s| {
                let free = !serving.contains(s);
                if !free {
                    self.quiet.insert(*s);
                }
                free
            });
        }
        for session in wanted {
            match start(session) {
                Ok(agent) => {
                    self.running.insert(session, agent);
                }
                Err(_) => {
                    self.quiet.insert(session);
                }
            }
        }
        !self.unwakeable && !self.running.is_empty()
    }
    /// A host asked for its agent.
    pub(super) fn woken(&mut self) {
        self.quiet.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::bail;

    #[test]
    fn the_token_decides_the_role() {
        assert_eq!(role_of("S-1-5-18", 0), Role::Broker);
        assert_eq!(role_of("S-1-5-18", 1), Role::Agent);
        assert_eq!(role_of("S-1-5-18", 7), Role::Agent);
        // The user (an older setup's task, or anyone starting the copy by
        // hand) never gets the SYSTEM roles.
        assert_eq!(role_of("S-1-5-21-1-2-3-1001", 0), Role::User);
        assert_eq!(role_of("S-1-5-21-1-2-3-1001", 1), Role::User);
        assert_eq!(role_of("S-1-5-32-544", 1), Role::User);
    }

    #[test]
    fn agents_go_only_to_the_approved_users_sessions() {
        let host = |session, sid: &str| Host {
            session,
            sid: sid.into(),
        };
        let a = "S-1-5-21-1-2-3-1001";
        let b = "S-1-5-21-1-2-3-1002";
        let hosts = [host(2, a), host(1, a), host(2, a), host(0, a), host(3, b)];
        // Never session 0, each session once, never another account's.
        assert_eq!(approved_sessions(&hosts, a), vec![1, 2]);
        assert_eq!(approved_sessions(&hosts, b), vec![3]);
        assert_eq!(approved_sessions(&[], a), Vec::<u32>::new());
        // Another user's copy of the same path in a session of their own,
        // or beside the approved user's: only the approved user's counts.
        assert_eq!(approved_sessions(&[host(1, b)], a), Vec::<u32>::new());
        assert_eq!(approved_sessions(&[host(1, a), host(1, b)], a), vec![1]);
    }

    /// Agents in tests: a number each, alive while in the shared set.
    #[derive(Default)]
    struct Agents {
        alive: std::cell::RefCell<BTreeSet<u32>>,
        /// Every start, by session.
        started: std::cell::RefCell<Vec<u32>>,
        next: std::cell::Cell<u32>,
    }
    impl Agents {
        fn start(&self, session: u32) -> Result<u32> {
            let id = self.next.get();
            self.next.set(id + 1);
            self.alive.borrow_mut().insert(id);
            self.started.borrow_mut().push(session);
            Ok(id)
        }
        fn pass(&self, roster: &mut Roster<u32>, approved: &[u32], serving: &[u32]) -> bool {
            roster.pass(
                |id| self.alive.borrow().contains(id),
                approved,
                || serving.to_vec(),
                |s| self.start(s),
            )
        }
        /// The agents in `session` go idle and exit (ids index `started`).
        fn end(&self, session: u32) {
            let started = self.started.borrow();
            self.alive
                .borrow_mut()
                .retain(|&id| started[id as usize] != session);
        }
        /// Every agent goes idle and exits, as with no viewer.
        fn idle(&self) {
            self.alive.borrow_mut().clear();
        }
        /// Runs a broker to its end, every agent going idle between
        /// passes; panics when it never ends.
        fn run(&self, roster: &mut Roster<u32>, approved: &[u32]) -> usize {
            for passes in 1..=100 {
                if !self.pass(roster, approved, &[]) {
                    return passes;
                }
                self.idle();
            }
            panic!(
                "the broker never exits: started {:?}",
                self.started.borrow()
            );
        }
    }

    #[test]
    fn an_idle_agent_is_never_restarted_unasked_in_any_wake_state() {
        // Created, or taken or missing (no event): one approved host, no
        // viewer. Each agent goes idle after it starts.
        for unwakeable in [false, true] {
            let agents = Agents::default();
            let mut roster = Roster::new(unwakeable);
            let passes = agents.run(&mut roster, &[1]);
            assert_eq!(*agents.started.borrow(), vec![1], "once ({unwakeable})");
            // With an event the broker sees the agent end, then exits;
            // without one it exits as soon as the agent starts.
            assert_eq!(passes, if unwakeable { 1 } else { 2 });
        }
    }

    #[test]
    fn the_broker_starts_each_session_once_and_again_only_when_woken() {
        let agents = Agents::default();
        let mut roster = Roster::new(false);
        assert!(agents.pass(&mut roster, &[1, 2], &[]));
        // Already running: no duplicate.
        assert!(agents.pass(&mut roster, &[1, 2], &[1, 2]));
        // A session that appears later gets one on the next pass.
        assert!(agents.pass(&mut roster, &[1, 2, 5], &[1, 2]));
        assert_eq!(*agents.started.borrow(), vec![1, 2, 5]);
        // An agent that went idle is not restarted by itself while the
        // others still run, however many passes go by...
        agents.end(1);
        for _ in 0..10 {
            assert!(agents.pass(&mut roster, &[1, 2, 5], &[2, 5]));
        }
        assert_eq!(*agents.started.borrow(), vec![1, 2, 5]);
        // ...but when its host rings the wake event.
        roster.woken();
        assert!(agents.pass(&mut roster, &[1, 2, 5], &[2, 5]));
        assert_eq!(*agents.started.borrow(), vec![1, 2, 5, 1]);
        // The pass that sees the last agent end exits; it starts nothing.
        agents.idle();
        assert!(!agents.pass(&mut roster, &[1, 2, 5], &[]));
        assert_eq!(agents.started.borrow().len(), 4);
        // The host's next request starts the task, a new broker, again.
        let mut roster = Roster::new(false);
        assert!(agents.pass(&mut roster, &[1], &[]));
        assert_eq!(agents.started.borrow().len(), 5);
    }

    #[test]
    fn without_a_wake_event_the_broker_starts_what_is_needed_and_exits() {
        // Another process holds the wake event's name, or it could not be
        // made: no host can ring it, so each start of the task is one pass.
        let agents = Agents::default();
        let mut roster = Roster::new(true);
        assert!(!agents.pass(&mut roster, &[1, 2], &[]));
        assert_eq!(*agents.started.borrow(), vec![1, 2]);
        // The host in session 2 asks again while session 1 streams: its
        // agent went idle, and only it is started.
        agents.end(2);
        let mut roster = Roster::new(true);
        assert!(!agents.pass(&mut roster, &[1, 2], &[1]));
        assert_eq!(*agents.started.borrow(), vec![1, 2, 2]);
        // Every agent still runs: nothing to start.
        let mut roster = Roster::new(true);
        assert!(!agents.pass(&mut roster, &[1, 2], &[1, 2]));
        assert_eq!(agents.started.borrow().len(), 3);
    }

    #[test]
    fn an_agent_the_broker_did_not_start_is_left_until_its_host_asks() {
        // One an earlier broker started still serves session 1.
        let agents = Agents::default();
        let mut roster = Roster::new(false);
        assert!(!agents.pass(&mut roster, &[1], &[1]), "nothing of its own");
        let mut roster = Roster::new(false);
        assert!(agents.pass(&mut roster, &[1, 2], &[1]));
        assert_eq!(*agents.started.borrow(), vec![2]);
        // That agent ends: not restarted until its host rings.
        for _ in 0..5 {
            assert!(agents.pass(&mut roster, &[1, 2], &[2]));
        }
        assert_eq!(*agents.started.borrow(), vec![2]);
        roster.woken();
        assert!(agents.pass(&mut roster, &[1, 2], &[2]));
        assert_eq!(*agents.started.borrow(), vec![2, 1]);
    }

    #[test]
    fn an_agent_that_cannot_start_is_not_retried_unasked() {
        // Alone, it ends the broker; each later start of the task (a host
        // asking) tries once more.
        let mut tries = 0;
        for _ in 0..5 {
            let mut roster = Roster::<u32>::new(false);
            let running = roster.pass(
                |_| true,
                &[1],
                Vec::new,
                |_| {
                    tries += 1;
                    bail!("no")
                },
            );
            assert!(!running);
        }
        assert_eq!(tries, 5, "each broker tries once");
        let mut roster = Roster::<u32>::new(false);
        let mut tries = 0;
        assert!(roster.pass(
            |_| true,
            &[1, 2],
            Vec::new,
            |s| {
                tries += 1;
                if s == 1 {
                    bail!("no")
                }
                Ok(s)
            }
        ));
        for _ in 0..5 {
            assert!(roster.pass(
                |_| true,
                &[1, 2],
                Vec::new,
                |_| {
                    tries += 1;
                    Ok(0)
                }
            ));
        }
        assert_eq!(tries, 2, "not again while session 2 runs");
    }

    #[test]
    fn only_system_agents_outside_session_0_count_as_running() {
        let p = |session, sid: &str| Host {
            session,
            sid: sid.into(),
        };
        let user = "S-1-5-21-1-2-3-1001";
        // The broker itself (session 0) and the user's own elevated copy
        // are not agents.
        assert_eq!(
            agent_sessions(&[p(0, SYSTEM_SID), p(1, user), p(2, SYSTEM_SID)]),
            vec![2]
        );
    }

    #[test]
    fn the_host_talks_only_to_system_in_its_session_or_itself_elevated() {
        let me = "S-1-5-21-1-2-3-1001";
        let id = |sid: &str, session, integrity| Identity {
            sid: sid.into(),
            session,
            integrity,
        };
        assert_eq!(
            judge_server(&id(SYSTEM_SID, 1, 0x4000), me, 1).unwrap(),
            Server::System
        );
        // The legacy helper: this very user, elevated, input only.
        assert_eq!(
            judge_server(&id(me, 1, HIGH), me, 1).unwrap(),
            Server::ElevatedUser
        );
        // A copy of the helper the user started without elevation.
        assert!(judge_server(&id(me, 1, MEDIUM), me, 1).is_err());
        // Another user, elevated or not.
        assert!(judge_server(&id("S-1-5-21-1-2-3-1002", 1, HIGH), me, 1).is_err());
        // Administrators or a service account are not SYSTEM.
        assert!(judge_server(&id("S-1-5-32-544", 1, 0x4000), me, 1).is_err());
        assert!(judge_server(&id("S-1-5-19", 1, 0x4000), me, 1).is_err());
        // SYSTEM, but serving from another session.
        assert!(judge_server(&id(SYSTEM_SID, 0, 0x4000), me, 1).is_err());
        assert!(judge_server(&id(SYSTEM_SID, 2, 0x4000), me, 1).is_err());
    }

    #[test]
    fn the_helper_serves_only_the_approved_user_in_its_session() {
        let approved = "S-1-5-21-1-2-3-1001";
        let id = |sid: &str, session| Identity {
            sid: sid.into(),
            session,
            integrity: MEDIUM,
        };
        assert!(judge_client(&id(approved, 1), approved, 1).is_ok());
        assert!(judge_client(&id("S-1-5-21-1-2-3-1002", 1), approved, 1).is_err());
        assert!(judge_client(&id(approved, 2), approved, 1).is_err());
        assert!(judge_client(&id(SYSTEM_SID, 1), approved, 1).is_err());
    }

    #[test]
    fn only_person_accounts_can_be_approved() {
        assert!(is_user_sid("S-1-5-21-3623811015-3361044348-30300820-1013"));
        assert!(is_user_sid(
            "S-1-12-1-1234567890-1234567890-1234567890-123456789"
        ));
        for sid in [
            "S-1-5-18",
            "S-1-5-19",
            "S-1-5-32-544",
            "S-1-1-0",
            "S-1-5-21-1-2-3",
            "S-1-5-21-1-2-3-4-5",
            "S-1-5-21-1-2-3-x",
            "S-1-5-21-1-2-3-99999999999",
            "S-1-12-1-1-2-3-4294967296",
            "S-1-12-1-1-2--4",
            "S-1-5-21-1-2-3-+1",
            "S-1-5-21-1-2-3-1001)(A;;GA;;;WD",
            "S-1-5-21-1-2-3-1001 ",
            "",
        ] {
            assert!(!is_user_sid(sid), "{sid}");
        }
    }

    #[test]
    fn matching_ids_alone_do_not_authorize_services_or_session_zero() {
        for (sid, session) in [
            ("S-1-5-21-1-2-3-1001", 0),
            (SYSTEM_SID, 1),
            ("S-1-5-19", 2),
            ("S-1-5-20", 3),
            ("", 4),
        ] {
            let client = Identity {
                sid: sid.into(),
                session,
                integrity: HIGH,
            };
            let server = Identity {
                sid: SYSTEM_SID.into(),
                session,
                integrity: 0x4000,
            };
            assert!(judge_client(&client, sid, session).is_err());
            assert!(judge_server(&server, sid, session).is_err());
        }
    }

    #[test]
    fn a_wake_rechecks_the_current_owner_before_retrying_a_failed_session() {
        let approved = "S-1-12-1-1-2-3-4294967295";
        let host = |session, sid: &str| Host {
            session,
            sid: sid.into(),
        };
        let sessions = |hosts: &[Host]| approved_sessions(hosts, approved);
        let mut roster = Roster::new(false);
        let initial = [host(2, approved), host(7, approved), host(0, approved)];
        let mut starts = Vec::new();
        assert!(roster.pass(
            |_| true,
            &sessions(&initial),
            Vec::new,
            |id| {
                starts.push(id);
                ensure!(id != 7, "session ended during startup");
                Ok(id)
            }
        ));
        assert_eq!(starts, [2, 7]);
        // Windows reused session 7 for a different account. Session 2 is
        // still serving and the approved user has returned in session 9.
        roster.woken();
        let current = [
            host(2, approved),
            host(7, "S-1-5-21-1-2-3-1002"),
            host(9, approved),
        ];
        assert!(roster.pass(
            |_| true,
            &sessions(&current),
            Vec::new,
            |id| {
                starts.push(id);
                Ok(id)
            }
        ));
        assert_eq!(starts, [2, 7, 9]);
        assert!(!roster.pass(|_| false, &[], Vec::new, |_| panic!("no hosts")));
    }
}
