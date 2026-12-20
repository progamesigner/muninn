//! The sole Vault serializes publisher assignments. Each campaign belongs to one live stream.
use super::wire::{Candidate, Leader};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::{mpsc, watch};
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Status, Streaming};

pub type Events = ReceiverStream<Result<Leader, Status>>;

pub struct Election {
    members: Mutex<VecDeque<Leader>>,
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
            .map(|m| m.url.clone())
            .collect()
    }

    pub fn valid(&self, leader: &Leader) -> bool {
        !leader.term.is_empty() && *self.current.borrow() == *leader
    }

    fn join(&self, url: String) -> Result<Leader, Status> {
        if !self.allowed.contains(&url) {
            return Err(Status::permission_denied("unregistered Search URL"));
        }
        let mut members = self.members.lock().unwrap();
        if members.iter().any(|m| m.url == url) {
            return Err(Status::already_exists("duplicate candidate"));
        }
        let mut bytes = [0; 16];
        getrandom::fill(&mut bytes).map_err(|_| Status::internal("term generation"))?;
        let id = u128::from_be_bytes(bytes);
        let member = Leader {
            url,
            epoch: self.epoch.clone(),
            term: format!("{id:032x}"),
        };
        members.push_back(member.clone());
        if members.len() == 1 {
            super::metrics::ELECTIONS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.current.send_replace(member.clone());
        }
        Ok(member)
    }

    fn leave(&self, member: &Leader) {
        let mut members = self.members.lock().unwrap();
        let was_leader = members.front() == Some(member);
        members.retain(|m| m != member);
        if was_leader {
            if !members.is_empty() {
                super::metrics::ELECTIONS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            self.current
                .send_replace(members.front().cloned().unwrap_or_default());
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
        let member = self.join(first.url)?;
        let (tx, rx) = mpsc::channel(1);
        tokio::spawn(async move {
            let mut updates = self.current.subscribe();
            let mut leader = updates.borrow_and_update().clone();
            'campaign: loop {
                if tx.try_send(Ok(leader)).is_err() {
                    break;
                }
                loop {
                    tokio::select! {
                        _ = tx.closed() => break 'campaign,
                        next = updates.changed() => {
                            if next.is_err() {
                                break 'campaign;
                            }
                            leader = updates.borrow_and_update().clone();
                            break;
                        }
                        beat = tokio::time::timeout(Duration::from_secs(10), input.message()) => {
                            if !matches!(beat, Ok(Ok(Some(ref c))) if c.url == member.url) {
                                break 'campaign;
                            }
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
    #[test]
    fn promotion_revokes_old_term_even_after_rejoin() {
        let mut e = Election::new("vault-1".into());
        Arc::get_mut(&mut e).unwrap().allowed = vec!["a".into(), "b".into()];
        let a = e.join("a".into()).unwrap();
        let b = e.join("b".into()).unwrap();
        assert_eq!(a.epoch, "vault-1");
        assert!(e.valid(&a));
        assert!(!e.valid(&b));
        assert!(e.join("a".into()).is_err());
        e.leave(&a);
        assert!(e.valid(&b));
        let again = e.join("a".into()).unwrap();
        e.leave(&b);
        assert!(!e.valid(&a));
        assert!(e.valid(&again));
    }
}
