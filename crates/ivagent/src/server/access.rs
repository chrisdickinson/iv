//! What a client may do: use the instances and sessions its owner has. It's told
//! that any other doesn't exist.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use futures::stream::{self, BoxStream, StreamExt};
use indexmap::IndexMap;
use ivcore::{Principal, RecordId, SessionId};
use ivllm::Message;
use serde_json::Value;
use tokio::runtime::Handle;
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use uuid::Uuid;

use crate::address::Side;
use crate::mcp::RpcError;
use crate::store::{Entry, Session};

use super::host::{
    BEAT, FOLLOW, Host, Identity, NO_PATCHES, STOPPING, failed, inputs, invalid, lock, profiles,
};
use super::loans;
use super::login::Pass;
use super::protocol::{
    Attached, CallInfo, Closed, CreateSession, InstanceInfo, InstanceRef, Lifetime, Made,
    MakeInstance, ReadConversation, SayToCall, SessionInfo, SessionRef, VERSION, Welcome,
};
use super::work::{AskedCall, KeptInstance, KeptLoan};

/// A [`Host`], for whoever a request is from.
#[derive(Clone)]
pub(super) struct Access {
    pub(super) host: Arc<Host>,
    pub(super) identity: Identity,
    /// Their login, if they needed one.
    pub(super) pass: Option<Pass>,
}

/// Does all of `work`, even if whoever asked for it hangs up partway.
pub(super) async fn whole<T: Send + 'static>(
    work: impl Future<Output = Result<T, RpcError>> + Send + 'static,
) -> Result<T, RpcError> {
    tokio::spawn(work).await.map_err(failed)?
}

pub(super) fn no_instance(instance: &InstanceRef) -> RpcError {
    invalid(format!("no instance `{instance}`"))
}

impl Access {
    pub(super) fn owner(&self) -> &Principal {
        &self.identity.owner
    }

    pub(super) fn describe(&self) -> Welcome {
        let Identity { owner, actor } = self.identity.clone();
        let options = &self.host.options;
        let runtime = &options.runtime;
        let runner = runtime.world(Side::Runner);
        Welcome {
            version: VERSION,
            owner,
            actor,
            image: runtime.image,
            image_profiles: profiles(&runtime.exports),
            inputs: inputs(&runtime.exports),
            runner_profiles: runner.map(|runner| profiles(runner)).unwrap_or_default(),
            triggers: options.triggers.clone(),
        }
    }

    // MARK: Instances

    /// Returns the owner's instance `instance`, whichever server runs it.
    pub(super) async fn find(&self, instance: &InstanceRef) -> Result<KeptInstance, RpcError> {
        let kept = self.host.options.work.instance(instance).await;
        kept.map_err(failed)?
            .filter(|kept| kept.owner == *self.owner())
            .ok_or_else(|| no_instance(instance))
    }

    /// Makes an instance. One that lasts as long as a connection has a while for
    /// one to take it. What the client `lends` it is the client's to lend for as
    /// long as it lasts, with the secrets that are returned.
    pub(super) async fn make(&self, make: MakeInstance) -> Result<Made, RpcError> {
        let MakeInstance { lifetime, lends } = make;
        let mut loans = Vec::with_capacity(lends.len());
        let mut secrets = IndexMap::new();
        for (input, lent) in lends {
            let exports = &self.host.options.runtime.exports;
            let fits = exports.check_lent(&input, &lent);
            fits.map_err(|error| invalid(error.to_string()))?;
            let (secret, hash) = loans::secret().map_err(failed)?;
            secrets.insert(input.clone(), secret);
            let secret = hash;
            loans.push(KeptLoan {
                input,
                lent,
                secret,
            });
        }
        // It's let go of as this returns.
        let holding = Holding::new(&self.host, true);
        let made = self.create(lifetime, false, holding.id, &loans).await?;
        Ok(Made {
            info: made.into(),
            secrets,
        })
    }

    /// Makes an instance that's there until what's returned with it is dropped.
    pub(super) async fn borrow(&self) -> Result<(KeptInstance, Holding), RpcError> {
        let holding = Holding::new(&self.host, false);
        let created = self.create(Lifetime::Connection, false, holding.id, &[]);
        Ok((created.await?, holding))
    }

    /// Makes an instance for one call, which outlasts that for a while.
    pub(super) async fn single(&self) -> Result<KeptInstance, RpcError> {
        let lifetime = Lifetime::Detached { seconds: None };
        self.create(lifetime, true, Uuid::now_v7(), &[]).await
    }

    async fn create(
        &self,
        lifetime: Lifetime,
        single: bool,
        holder: Uuid,
        loans: &[KeptLoan],
    ) -> Result<KeptInstance, RpcError> {
        let owner = self.owner().clone();
        let created = self.host.create(owner, lifetime, single, holder, loans);
        let created = created.await?;
        // Removing someone closes the instances they have by then. If that was
        // since this request was let in, it may have missed this one.
        if let Some(pass) = &self.pass
            && pass.owner().await.map_err(failed)?.as_ref() != Some(self.owner())
        {
            let work = &self.host.options.work;
            let closing = work.close(&created.instance, Closed::Asked).await;
            closing.map_err(failed)?;
            return Err(invalid("you can't use this server any more"));
        }
        Ok(created)
    }

    pub(super) async fn instances(&self) -> Result<Vec<InstanceInfo>, RpcError> {
        let own = self.host.options.work.instances(self.owner()).await;
        Ok(own.map_err(failed)?.into_iter().map(Into::into).collect())
    }

    /// Closes an instance, returning once it's gone.
    pub(super) async fn close(&self, instance: &InstanceRef) -> Result<(), RpcError> {
        self.find(instance).await?;
        let work = &self.host.options.work;
        work.close(instance, Closed::Asked).await.map_err(failed)?;
        self.host.poke.notify_one();
        // There's nothing to read after the end.
        while !work
            .published(instance, i64::MAX)
            .await
            .map_err(failed)?
            .gone
        {
            tokio::time::sleep(FOLLOW / 5).await;
        }
        Ok(())
    }

    /// Attaches to an instance. If it's to `hold` one that lasts as long as a
    /// connection, that lasts as long as what's returned.
    pub(super) async fn attach(
        &self,
        instance: &InstanceRef,
        hold: bool,
    ) -> Result<(Attached, Listening), RpcError> {
        let kept = self.find(instance).await?;
        let mut holding = None;
        if hold {
            let id = holding.insert(Holding::new(&self.host, true)).id;
            let held = self.host.options.work.hold(instance, id).await;
            if !held.map_err(failed)? {
                return Err(no_instance(instance));
            }
        }
        let listening = self.host.listen(instance).await;
        let (telling, receiver, calls) = listening.map_err(failed)?;
        let mut tasks = JoinSet::new();
        tasks.spawn(telling);
        let running = calls.iter().filter(|call| call.outcome.is_none()).count();
        let info = InstanceInfo {
            running,
            ..kept.into()
        };
        let listening = Listening {
            receiver,
            _telling: tasks,
            _holding: holding,
        };
        Ok((Attached { info, calls }, listening))
    }

    // MARK: Calls

    /// Asks for a call, once it's known that it can start.
    pub(super) async fn call(
        &self,
        instance: &InstanceRef,
        call: AskedCall,
    ) -> Result<(), RpcError> {
        if self.host.stopping.load(Ordering::SeqCst) {
            return Err(invalid(STOPPING));
        }
        let options = &self.host.options;
        let CallInfo { side, profile, .. } = &call.info;
        let world = options.runtime.world(*side);
        let world = world.ok_or_else(|| invalid(NO_PATCHES))?;
        let checked = world.check(profile, &call.hook, &call.input);
        checked.map_err(|error| invalid(error.to_string()))?;
        let asked = options.work.ask(instance, &call).await;
        if !asked.map_err(failed)? {
            return Err(no_instance(instance));
        }
        self.host.poke.notify_one();
        Ok(())
    }

    /// Asks for a call to be cancelled.
    pub(super) async fn cancel(
        &self,
        instance: &InstanceRef,
        root: RecordId,
    ) -> Result<(), RpcError> {
        self.find(instance).await?;
        let cancelled = self.host.options.work.cancel(instance, root).await;
        if !cancelled.map_err(failed)? {
            return Err(invalid(format!("no call `{root}`")));
        }
        self.host.poke.notify_one();
        Ok(())
    }

    pub(super) async fn say(&self, say: SayToCall) -> Result<bool, RpcError> {
        let SayToCall {
            instance,
            root,
            text,
        } = say;
        self.find(&instance).await?;
        // Another server would know whether its agent is listening.
        let hosted = self.host.named(&instance);
        let listening = hosted.is_none_or(|hosted| hosted.inbox(root).is_some());
        let work = &self.host.options.work;
        let said = listening && work.say(&instance, root, &text).await.map_err(failed)?;
        self.host.poke.notify_one();
        Ok(said)
    }

    // MARK: Sessions

    /// Returns what the owner calls session `id`.
    pub(super) async fn sign(&self, id: SessionId) -> Result<SessionRef, RpcError> {
        let signed = self.host.sign(id, self.owner()).await;
        Ok(signed.map_err(failed)?.into())
    }

    async fn signed(&self, session: Session) -> Result<SessionInfo, RpcError> {
        Ok(SessionInfo {
            signed: self.sign(session.id).await?,
            session,
        })
    }

    pub(super) async fn create_session(
        &self,
        create: CreateSession,
    ) -> Result<SessionInfo, RpcError> {
        let CreateSession { profile, title } = create;
        let store = &self.host.options.store;
        let session = store.create_session(self.owner(), &profile, &title).await;
        self.signed(session.map_err(failed)?).await
    }

    pub(super) async fn sessions(&self) -> Result<Vec<SessionInfo>, RpcError> {
        let sessions = self.host.options.store.sessions(self.owner()).await;
        let sessions = sessions.map_err(failed)?.into_iter();
        futures::future::try_join_all(sessions.map(|session| self.signed(session))).await
    }

    /// Returns the owner's session that `signed` names.
    pub(super) async fn session(&self, signed: &SessionRef) -> Result<Session, RpcError> {
        let session = self.host.session(signed.as_str(), self.owner()).await;
        let session = session.map_err(failed)?;
        session.ok_or_else(|| invalid(format!("no session `{}`", signed.as_str())))
    }

    pub(super) async fn read_session(&self, signed: &SessionRef) -> Result<Vec<Entry>, RpcError> {
        let session = self.session(signed).await?;
        let store = &self.host.options.store;
        store.transcript(session.id).await.map_err(failed)
    }

    pub(super) async fn read_conversation(
        &self,
        read: ReadConversation,
    ) -> Result<Vec<Message>, RpcError> {
        let ReadConversation {
            instance,
            conversation,
        } = read;
        self.find(&instance).await?;
        let here = self.host.named(&instance).is_some_and(|hosted| {
            let state = lock(&hosted.state);
            state.conversations.contains(&conversation)
        });
        let options = &self.host.options;
        let ran = options.work.has_conversation(&instance, conversation);
        if !here && !ran.await.map_err(failed)? {
            return Err(invalid(format!("no conversation `{conversation}`")));
        }
        options.store.messages(conversation).await.map_err(failed)
    }
}

impl From<KeptInstance> for InstanceInfo {
    fn from(kept: KeptInstance) -> Self {
        Self {
            instance: kept.instance,
            created_at: kept.created_at,
            expires_at: kept.expires_at,
            running: kept.running,
        }
    }
}

/// What an instance that lasts as long as a connection is held by. Once it's
/// dropped, the instance closes: at once, or after a while if whoever held it
/// may come back.
pub(super) struct Holding {
    host: Arc<Host>,
    id: Uuid,
    returning: bool,
}

impl Holding {
    fn new(host: &Arc<Host>, returning: bool) -> Self {
        Self {
            host: host.clone(),
            id: Uuid::now_v7(),
            returning,
        }
    }
}

impl Drop for Holding {
    fn drop(&mut self) {
        // Without one, the process is ending.
        let Ok(runtime) = Handle::try_current() else {
            return;
        };
        let (host, id, returning) = (self.host.clone(), self.id, self.returning);
        runtime.spawn(async move {
            // Once this server is gone, the others see that the client is too.
            while !host.stopping.load(Ordering::SeqCst) {
                match host.options.work.release(id, returning).await {
                    Ok(()) => break,
                    Err(error) => tracing::warn!("couldn't let go of an instance: {error:#}"),
                }
                tokio::time::sleep(BEAT).await;
            }
            host.poke.notify_one();
        });
    }
}

/// What happens in an instance, as notices, for as long as it's kept.
pub(super) struct Listening {
    receiver: mpsc::Receiver<Value>,
    _telling: JoinSet<()>,
    _holding: Option<Holding>,
}

impl Listening {
    /// Returns the next notice, or `None` once there are no more.
    pub(super) async fn next(&mut self) -> Option<Value> {
        self.receiver.recv().await
    }

    pub(super) fn stream(self) -> BoxStream<'static, Value> {
        let notices = stream::unfold(self, |mut listening| async {
            let notice = listening.next().await?;
            Some((notice, listening))
        });
        notices.boxed()
    }
}
