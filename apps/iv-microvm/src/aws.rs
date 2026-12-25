//! AWS Lambda MicroVMs.

use anyhow::Context;
use async_trait::async_trait;
use aws_config::BehaviorVersion;
use aws_sdk_lambdamicrovms::Client;
use aws_sdk_lambdamicrovms::error::{ProvideErrorMetadata, SdkError};
use aws_sdk_lambdamicrovms::types::{
    MicrovmImageVersionState, MicrovmImageVersionStatus, MicrovmState, PortSpecification,
};
use clap::Args;

use crate::{Backend, Vm};

/// How long a token lasts, in minutes: the most there is.
const TOKEN_MINUTES: i32 = 60;
/// The longest a MicroVM may live, in seconds: the service's limit.
const MAX_LIFETIME: i64 = 8 * 60 * 60;

/// The image VMs run, and how.
#[derive(Args, Clone, Debug)]
pub struct Image {
    /// The MicroVM image's ARN. It's built outside iv, e.g. with Terraform.
    #[arg(long, env = "IV_MICROVM_IMAGE")]
    pub image: String,
    /// The image's version; its latest active one by default.
    #[arg(long, env = "IV_MICROVM_IMAGE_VERSION")]
    pub image_version: Option<String>,
    /// How many seconds a VM may live. iv ends each when its owner does;
    /// this ends those it couldn't.
    #[arg(
        long,
        env = "IV_MICROVM_MAX_LIFETIME",
        default_value_t = MAX_LIFETIME as i32,
        value_parser = clap::value_parser!(i32).range(1..=MAX_LIFETIME),
    )]
    pub max_lifetime: i32,
    /// The port `ivcli serve` listens on in the VM.
    #[arg(long, env = "IV_MICROVM_PORT", default_value_t = 8080)]
    pub port: u16,
}

/// Runs VMs with the credentials and region of the standard AWS chain.
pub struct Aws {
    client: Client,
    image: Image,
}

impl Aws {
    pub async fn new(image: Image) -> Self {
        let config = aws_config::load_defaults(BehaviorVersion::latest()).await;
        Self {
            client: Client::new(&config),
            image,
        }
    }
}

/// Returns an SDK error with the service's message, which the error's own
/// leaves out if it's of a kind the SDK doesn't know, e.g. an expired token.
fn explain<E>(error: SdkError<E>) -> anyhow::Error
where
    E: ProvideErrorMetadata + std::error::Error + Send + Sync + 'static,
{
    let message = error.message().map(str::to_owned);
    let error = anyhow::Error::new(error);
    match message {
        Some(message) if !format!("{error:#}").contains(&message) => {
            anyhow::anyhow!("{error:#}: {message}")
        }
        _ => error,
    }
}

#[async_trait]
impl Backend for Aws {
    async fn check(&self) -> anyhow::Result<()> {
        let Image {
            image,
            image_version,
            ..
        } = &self.image;
        let Some(version) = image_version else {
            let found = self
                .client
                .get_microvm_image()
                .image_identifier(image)
                .send()
                .await
                .map_err(explain)
                .with_context(|| format!("looking up image `{image}`"))?;
            anyhow::ensure!(
                found.latest_active_image_version.is_some(),
                "image `{image}` has no active version (it's {})",
                found.state
            );
            return Ok(());
        };
        let found = self
            .client
            .get_microvm_image_version()
            .image_identifier(image)
            .image_version(version)
            .send()
            .await
            .map_err(explain)
            .with_context(|| format!("looking up version {version} of image `{image}`"))?;
        anyhow::ensure!(
            found.state == MicrovmImageVersionState::Successful
                && found.status == MicrovmImageVersionStatus::Active,
            "version {version} of image `{image}` can't be run: it's {} and {}{}",
            found.state,
            found.status,
            found
                .state_reason
                .map(|reason| format!(" ({reason})"))
                .unwrap_or_default()
        );
        Ok(())
    }

    async fn run(&self) -> anyhow::Result<String> {
        let vm = self
            .client
            .run_microvm()
            .image_identifier(&self.image.image)
            .set_image_version(self.image.image_version.clone())
            .maximum_duration_in_seconds(self.image.max_lifetime)
            .send()
            .await
            .map_err(explain)
            .context("starting a MicroVM")?;
        Ok(vm.microvm_id)
    }

    async fn get(&self, id: &str) -> anyhow::Result<Option<Vm>> {
        let vm = match self
            .client
            .get_microvm()
            .microvm_identifier(id)
            .send()
            .await
        {
            Ok(vm) => vm,
            Err(error)
                if error
                    .as_service_error()
                    .is_some_and(|error| error.is_resource_not_found_exception()) =>
            {
                return Ok(None);
            }
            Err(error) => {
                return Err(explain(error)).with_context(|| format!("looking up MicroVM `{id}`"));
            }
        };
        Ok(Some(match vm.state {
            MicrovmState::Pending => Vm::Starting,
            MicrovmState::Running => Vm::Running {
                url: format!("https://{}", vm.endpoint),
            },
            state => Vm::Stopped(match vm.state_reason {
                Some(reason) => format!("{state} ({reason})"),
                None => state.to_string(),
            }),
        }))
    }

    async fn authorize(&self, id: &str) -> anyhow::Result<Vec<(String, String)>> {
        let port = self.image.port;
        let issued = self
            .client
            .create_microvm_auth_token()
            .microvm_identifier(id)
            .expiration_in_minutes(TOKEN_MINUTES)
            .allowed_ports(PortSpecification::Port(port.into()))
            .send()
            .await
            .map_err(explain)?;
        let mut headers: Vec<_> = issued.auth_token.into_iter().collect();
        headers.push(("X-aws-proxy-port".to_owned(), port.to_string()));
        Ok(headers)
    }

    async fn terminate(&self, id: &str) -> anyhow::Result<()> {
        match self
            .client
            .terminate_microvm()
            .microvm_identifier(id)
            .send()
            .await
        {
            Ok(_) => Ok(()),
            Err(error)
                if error
                    .as_service_error()
                    .is_some_and(|error| error.is_resource_not_found_exception()) =>
            {
                Ok(())
            }
            Err(error) => Err(explain(error)).with_context(|| format!("ending MicroVM `{id}`")),
        }
    }
}
