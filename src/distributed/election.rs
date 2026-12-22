//! The sole Vault serializes publisher assignments. Each campaign belongs to one live stream.
//!
//! Every new view reaches all replicas through the publisher, so its speed bounds theirs.
//! Candidates open the same view and report how long that took, which compares their hosts
//! on the real workload. An election happens only while there is no publisher: a working
//! one keeps its assignment, because replacing it would discard the view it is building.
use super::wire::{Candidate, Leader};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::{mpsc, watch};
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Status, Streaming};

pub type Events = ReceiverStream<Result<Leader, Status>>;

/// How long the first candidate waits for others, enough for a reconnect after Vault restarts.
const GATHER: Duration = Duration::from_secs(3);

struct Member {
    leader: Leader,
    /// `None` until the candidate serves a complete view; older versions never report it.
    open_micros: Option<u64>,
}

pub struct Election {
    members: Mutex<Vec<Member>>,
    current: watch::Sender<Leader>,
    epoch: String,
    allowed: Vec<String>,
}

impl Election {
    pub fn new(epoch: String) -> Arc<Self> {
        let allowed = std::env::var("MUNINN_SEARCH_PEERS")
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|url| !url.is_empty())
            .map(str::to_owned)
            .collect();
        Arc::new(Self {
            members: Mutex::default(),
            current: watch::Sender::new(Leader::default()),
            epoch,
            allowed,
        })
    }

    pub fn peers(&self) -> Vec<String> {
        self.members
            .lock()
            .unwrap()
            .iter()
            .map(|m| m.leader.url.clone())
            .collect()
    }

    pub fn valid(&self, leader: &Leader) -> bool {
        !leader.term.is_empty() && *self.current.borrow() == *leader
    }

    fn vacant(&self) -> bool {
        self.current.borrow().term.is_empty()
    }

    /// Assign the fastest candidate serving a view, else the one that has waited longest.
    fn elect(&self, members: &[Member]) {
        let best = members
            .iter()
            .min_by_key(|m| m.open_micros.unwrap_or(u64::MAX));
        if let Some(m) = best {
            super::metrics::ELECTIONS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            tracing::info!(leader = %m.leader.url, open_micros = ?m.open_micros, "publisher elected");
        }
        self.current
            .send_replace(best.map(|m| m.leader.clone()).unwrap_or_default());
    }

    fn join(&self, candidate: Candidate) -> Result<Leader, Status> {
        let Candidate { url, open_micros } = candidate;
        if !self.allowed.contains(&url) {
            return Err(Status::permission_denied("unregistered Search URL"));
        }
        let mut members = self.members.lock().unwrap();
        if members.iter().any(|m| m.leader.url == url) {
            return Err(Status::already_exists("duplicate candidate"));
        }
        let mut bytes = [0; 16];
        getrandom::fill(&mut bytes).map_err(|_| Status::internal("term generation"))?;
        let id = u128::from_be_bytes(bytes);
        let leader = Leader {
            url,
            epoch: self.epoch.clone(),
            term: format!("{id:032x}"),
        };
        members.push(Member {
            leader: leader.clone(),
            open_micros,
        });
        let complete = self
            .allowed
            .iter()
            .all(|url| members.iter().any(|m| m.leader.url == *url));
        if complete && self.vacant() {
            self.elect(&members);
        }
        Ok(leader)
    }

    /// Stop waiting for candidates that have not connected.
    fn settle(&self) {
        let members = self.members.lock().unwrap();
        if self.vacant() {
            self.elect(&members);
        }
    }

    fn report(&self, member: &Leader, open_micros: Option<u64>) {
        let mut members = self.members.lock().unwrap();
        if let Some(m) = members.iter_mut().find(|m| m.leader == *member) {
            m.open_micros = open_micros;
        }
    }

    fn leave(&self, member: &Leader) {
        let mut members = self.members.lock().unwrap();
        members.retain(|m| m.leader != *member);
        if self.valid(member) {
            self.elect(&members);
        }
    }

    pub async fn campaign(
        self: Arc<Self>,
        mut input: Streaming<Candidate>,
    ) -> Result<Events, Status> {
        let first = tokio::time::timeout(Duration::from_secs(5), input.message())
            .await
            .map_err(|_| Status::deadline_exceeded("registration"))??
            .ok_or_else(|| Status::invalid_argument("missing candidate"))?;
        let member = self.join(first)?;
        let (tx, rx) = mpsc::channel(1);
        tokio::spawn(async move {
            let mut updates = self.current.subscribe();
            updates.mark_changed();
            let gathered = tokio::time::sleep(GATHER);
            tokio::pin!(gathered);
            let mut settled = false;
            loop {
                tokio::select! {
                    _ = tx.closed() => break,
                    next = updates.changed() => {
                        if next.is_err() {
                            break;
                        }
                        let leader = updates.borrow_and_update().clone();
                        if !leader.term.is_empty() && tx.try_send(Ok(leader)).is_err() {
                            break;
                        }
                    }
                    _ = &mut gathered, if !settled => {
                        settled = true;
                        self.settle();
                    }
                    beat = tokio::time::timeout(Duration::from_secs(10), input.message()) => {
                        match beat {
                            Ok(Ok(Some(c))) if c.url == member.url => {
                                self.report(&member, c.open_micros);
                            }
                            _ => break,
                        }
                    }
                }
            }
            self.leave(&member);
        });
        Ok(ReceiverStream::new(rx))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn election(urls: &[&str]) -> Arc<Election> {
        let mut e = Election::new("vault-1".into());
        Arc::get_mut(&mut e).unwrap().allowed = urls.iter().map(|u| u.to_string()).collect();
        e
    }

    fn candidate(url: &str, open_micros: Option<u64>) -> Candidate {
        Candidate {
            url: url.into(),
            open_micros,
        }
    }

    #[test]
    fn promotion_revokes_old_term_even_after_rejoin() {
        let e = election(&["a", "b"]);
        let a = e.join(candidate("a", None)).unwrap();
        let b = e.join(candidate("b", None)).unwrap();
        assert_eq!(a.epoch, "vault-1");
        assert!(e.valid(&a));
        assert!(!e.valid(&b));
        assert!(e.join(candidate("a", None)).is_err());
        e.leave(&a);
        assert!(e.valid(&b));
        let again = e.join(candidate("a", None)).unwrap();
        e.leave(&b);
        assert!(!e.valid(&a));
        assert!(e.valid(&again));
    }

    #[test]
    fn the_first_election_waits_for_every_peer_or_the_deadline() {
        let e = election(&["slow", "fast", "absent"]);
        let slow = e.join(candidate("slow", Some(5_000))).unwrap();
        assert!(
            !e.valid(&slow),
            "arriving first must not decide the election"
        );
        let fast = e.join(candidate("fast", Some(1_000))).unwrap();
        assert!(e.vacant());
        e.settle();
        assert!(e.valid(&fast));

        let e = election(&["slow", "fast"]);
        e.join(candidate("slow", Some(5_000))).unwrap();
        let fast = e.join(candidate("fast", Some(1_000))).unwrap();
        assert!(e.valid(&fast), "no reason to wait once every peer is here");
    }

    #[test]
    fn a_vacancy_goes_to_the_fastest_peer_serving_a_view() {
        let e = election(&["a", "b", "c", "d"]);
        let a = e.join(candidate("a", Some(1))).unwrap();
        e.settle();
        assert!(e.valid(&a));
        e.join(candidate("b", None)).unwrap();
        let c = e.join(candidate("c", Some(9_000))).unwrap();
        let d = e.join(candidate("d", None)).unwrap();
        // The heartbeat carries readiness gained after joining.
        e.report(&d, Some(2_000));
        e.leave(&a);
        assert!(e.valid(&d));
        e.leave(&d);
        assert!(e.valid(&c), "a warming peer yields to a slower ready one");
    }

    #[test]
    fn a_working_publisher_is_never_replaced() {
        let e = election(&["slow", "fast"]);
        let slow = e.join(candidate("slow", Some(9_000))).unwrap();
        e.settle();
        let fast = e.join(candidate("fast", Some(1))).unwrap();
        e.report(&fast, Some(1));
        e.settle();
        assert!(e.valid(&slow));
    }
}
