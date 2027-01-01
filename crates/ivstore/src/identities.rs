//! Who may log in to a hosted server.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use ivagent::server::Identities;
use ivagent::server::protocol::Closed;
use ivcore::Principal;
use thiserror::Error;
use uuid::Uuid;

use crate::PgStore;
use crate::work::close;

/// Someone who may log in, and who they are here.
#[derive(Clone, Debug, PartialEq, Eq, sqlx::FromRow)]
pub struct Allowed {
    pub subject: String,
    #[sqlx(try_from = "String")]
    pub owner: Principal,
    pub created_at: DateTime<Utc>,
}

/// Why someone can't be allowed.
#[derive(Debug, Error)]
pub enum AllowError {
    #[error("they're already allowed, as `{0}`; remove them first")]
    Already(Principal),
    /// Login doesn't keep apart what people's tools do to the machine they
    /// share, and nothing says yet whether a runner's factories do.
    #[error(
        "`{0}` is already allowed, and a server takes one person for now: their agents could read \
         each other's files. If this is another login of theirs, add `--as {0}`"
    )]
    Another(Principal),
    #[error("there's no `{0}` here, with a login or a session")]
    Unknown(Principal),
    #[error(transparent)]
    Database(#[from] sqlx::Error),
}

/// Who was removed, and how many instances of theirs were closed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Removed {
    pub owner: Principal,
    pub closed: usize,
}

impl PgStore {
    /// Allows `subject`, as `issuer` calls them, and returns who they are here:
    /// `owner`, or someone new.
    pub async fn allow(
        &self,
        issuer: &str,
        subject: &str,
        owner: Option<Principal>,
    ) -> Result<Principal, AllowError> {
        let mut tx = self.pool.begin().await?;
        // So that two at once can't each be the only one.
        sqlx::query("lock table identities in share row exclusive mode")
            .execute(&mut *tx)
            .await?;
        let already: Option<String> =
            sqlx::query_scalar("select owner from identities where issuer = $1 and subject = $2")
                .bind(issuer)
                .bind(subject)
                .fetch_optional(&mut *tx)
                .await?;
        if let Some(already) = already.map(Principal::from) {
            return match owner {
                Some(owner) if owner != already => Err(AllowError::Already(already)),
                _ => Ok(already),
            };
        }
        if let Some(owner) = &owner {
            let known: bool = sqlx::query_scalar(
                "select $1 = $2 or exists (select from identities where owner = $1) \
                 or exists (select from sessions where owner = $1)",
            )
            .bind(owner.as_str())
            .bind(Principal::LOCAL)
            .fetch_one(&mut *tx)
            .await?;
            if !known {
                return Err(AllowError::Unknown(owner.clone()));
            }
        }
        let owner = owner.unwrap_or_else(|| Uuid::now_v7().to_string().into());
        let another: Option<String> =
            sqlx::query_scalar("select owner from identities where owner <> $1 limit 1")
                .bind(owner.as_str())
                .fetch_optional(&mut *tx)
                .await?;
        if let Some(another) = another {
            return Err(AllowError::Another(another.into()));
        }
        sqlx::query("insert into identities (issuer, subject, owner) values ($1, $2, $3)")
            .bind(issuer)
            .bind(subject)
            .bind(owner.as_str())
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(owner)
    }

    /// Stops allowing `subject`, and closes their owner's instances, whichever
    /// server runs them. Returns `None` if they weren't allowed.
    pub async fn remove(&self, issuer: &str, subject: &str) -> anyhow::Result<Option<Removed>> {
        // On its own, and first: a request that's making an instance checks
        // afterwards that its login is still good, so either it finds this or
        // what follows finds the instance.
        let owner: Option<String> = sqlx::query_scalar(
            "delete from identities where issuer = $1 and subject = $2 returning owner",
        )
        .bind(issuer)
        .bind(subject)
        .fetch_optional(&self.pool)
        .await?;
        let Some(owner) = owner else {
            return Ok(None);
        };
        let mut tx = self.begin().await?;
        let instances: Vec<String> =
            sqlx::query_scalar("select name from instances where owner = $1 order by name")
                .bind(&owner)
                .fetch_all(&mut *tx)
                .await?;
        for instance in &instances {
            close(&mut tx, instance, Closed::Asked).await?;
        }
        tx.commit().await?;
        Ok(Some(Removed {
            owner: owner.into(),
            closed: instances.len(),
        }))
    }

    /// Returns whom `issuer` can log in, oldest first.
    pub async fn allowed(&self, issuer: &str) -> anyhow::Result<Vec<Allowed>> {
        let allowed = sqlx::query_as(
            "select subject, owner, created_at from identities where issuer = $1 \
             order by created_at, subject",
        );
        Ok(allowed.bind(issuer).fetch_all(&self.pool).await?)
    }
}

#[async_trait]
impl Identities for PgStore {
    async fn owner(&self, issuer: &str, subject: &str) -> anyhow::Result<Option<Principal>> {
        let owner: Option<String> =
            sqlx::query_scalar("select owner from identities where issuer = $1 and subject = $2")
                .bind(issuer)
                .bind(subject)
                .fetch_optional(&self.pool)
                .await?;
        Ok(owner.map(Principal::from))
    }
}
