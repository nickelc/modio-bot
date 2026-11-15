use std::sync::{Arc, Mutex};

use modio::Client as Modio;
use twilight_gateway::{ConfigBuilder, EventTypeFlags, Intents, Shard};
use twilight_http::Client;
use twilight_http::client::InteractionClient;
use twilight_model::application::interaction::InteractionData;
use twilight_model::gateway::event::Event;
use twilight_model::gateway::payload::outgoing::update_presence::UpdatePresencePayload;
use twilight_model::gateway::presence::{ActivityType, MinimalActivity, Status};
use twilight_model::id::Id;
use twilight_model::id::marker::ApplicationMarker;
use twilight_model::user::CurrentUser;

use crate::commands;
use crate::db::types::GuildId;
use crate::db::{Autocompletion, DbPool, Settings, Subscriptions};
use crate::error::Error;
use crate::metrics::Metrics;

pub const EVENTS: EventTypeFlags = EventTypeFlags::from_bits_retain(
    EventTypeFlags::READY.bits()
        | EventTypeFlags::GUILD_CREATE.bits()
        | EventTypeFlags::GUILD_DELETE.bits()
        | EventTypeFlags::INTERACTION_CREATE.bits(),
);

#[derive(Clone)]
pub struct Context {
    pub application_id: Id<ApplicationMarker>,
    pub client: Arc<Client>,
    pub cache: Arc<Cache>,
    pub modio: Arc<Modio>,
    pub settings: Settings,
    pub subscriptions: Subscriptions,
    pub autocompletion: Autocompletion,
    pub metrics: Metrics,
}

#[derive(Debug)]
pub struct Cache {
    current_user: Mutex<Option<CurrentUser>>,
}

impl Cache {
    fn new() -> Self {
        Self {
            current_user: Mutex::new(None),
        }
    }

    fn cache_current_user(&self, current_user: CurrentUser) {
        self.current_user
            .lock()
            .expect("current user poisoned")
            .replace(current_user);
    }

    pub fn current_user(&self) -> Option<CurrentUser> {
        self.current_user
            .lock()
            .expect("current user poisoned")
            .clone()
    }
}

impl Context {
    pub async fn new(
        token: &str,
        modio: Modio,
        pool: DbPool,
        metrics: Metrics,
    ) -> Result<Self, Error> {
        let cache = Cache::new();
        let client = Client::new(token.to_owned());
        let application = client.current_user_application().await?.model().await?;

        Ok(Context {
            application_id: application.id,
            client: Arc::new(client),
            cache: Arc::new(cache),
            modio: Arc::new(modio),
            settings: Settings { pool: pool.clone() },
            subscriptions: Subscriptions { pool: pool.clone() },
            autocompletion: Autocompletion { pool },
            metrics,
        })
    }

    pub fn interaction(&self) -> InteractionClient<'_> {
        self.client.interaction(self.application_id)
    }
}

pub async fn initialize(token: &str, context: &Context) -> Result<Vec<Shard>, Error> {
    let interaction = context.interaction();
    commands::register(&interaction).await?;

    let presence = UpdatePresencePayload::new(
        [MinimalActivity {
            kind: ActivityType::Playing,
            name: "/help".into(),
            url: None,
        }
        .into()],
        false,
        None,
        Status::Online,
    )
    .expect("required activity is provided");

    let config = ConfigBuilder::new(token.to_owned(), Intents::GUILDS)
        .presence(presence)
        .build();

    let info = context.client.gateway().authed().await?.model().await?;

    tracing::info!("Number of shards: {}", info.shards);

    let shards = twilight_gateway::bucket(0, 1, info.shards)
        .map(|id| Shard::with_config(id, config.clone()))
        .collect();

    Ok(shards)
}

pub async fn handle_event(event: Event, context: Context) {
    match event {
        Event::UserUpdate(user_update) => {
            context.cache.cache_current_user(user_update.0);
        }
        Event::Ready(ready) => {
            context.cache.cache_current_user(ready.user);

            let guilds = ready
                .guilds
                .iter()
                .map(|g| GuildId(g.id))
                .collect::<Vec<_>>();
            tracing::info!("Guilds: {guilds:?}");
            context.metrics.guilds.set(ready.guilds.len() as u64);

            if let Err(e) = context.subscriptions.cleanup(&guilds) {
                tracing::error!("{e}");
            }
            let guilds = ready
                .guilds
                .into_iter()
                .map(|g| GuildId(g.id))
                .collect::<Vec<_>>();
            if let Err(e) = context.settings.cleanup(&guilds) {
                tracing::error!("{e}");
            }
        }
        Event::InteractionCreate(interaction) => match &interaction.data {
            Some(InteractionData::ApplicationCommand(command)) => {
                commands::handle_command(&context, &interaction, command).await;
            }
            Some(InteractionData::MessageComponent(component)) => {
                commands::handle_component(&context, &interaction, component).await;
            }
            _ => {}
        },
        _ => {}
    }
}
