use std::sync::Arc;

use modio::Client as Modio;
use twilight_cache_inmemory::{InMemoryCache, ResourceType};
use twilight_gateway::{ConfigBuilder, EventTypeFlags, Intents, Shard, ShardId};
use twilight_http::Client;
use twilight_http::client::InteractionClient;
use twilight_model::application::interaction::InteractionData;
use twilight_model::gateway::event::Event;
use twilight_model::gateway::payload::outgoing::update_presence::UpdatePresencePayload;
use twilight_model::gateway::presence::{ActivityType, MinimalActivity, Status};
use twilight_model::id::Id;
use twilight_model::id::marker::ApplicationMarker;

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
    pub cache: Arc<InMemoryCache>,
    pub modio: Arc<Modio>,
    pub settings: Settings,
    pub subscriptions: Subscriptions,
    pub autocompletion: Autocompletion,
    pub metrics: Metrics,
}

impl Context {
    pub async fn new(
        token: &str,
        modio: Modio,
        pool: DbPool,
        metrics: Metrics,
    ) -> Result<Self, Error> {
        let cache = InMemoryCache::builder()
            .resource_types(ResourceType::USER_CURRENT)
            .build();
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

fn bucket(
    bucket_id: u16,
    buckets: u16,
    shards: u32,
) -> impl DoubleEndedIterator<Item = ShardId> + ExactSizeIterator {
    let bucket_id = u32::from(bucket_id);
    let buckets = u32::from(buckets);

    let (q, r) = (shards / buckets, shards % buckets);

    let len = q + u32::from(bucket_id < r);
    let start = bucket_id * q + r.min(bucket_id);

    (start..start + len).map(move |id| ShardId::new(id, shards))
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

    let shards = bucket(0, 1, info.shards)
        .map(|id| Shard::with_config(id, config.clone()))
        .collect();

    Ok(shards)
}

pub async fn handle_event(event: Event, context: Context) {
    context.cache.update(&event);

    match event {
        Event::Ready(ready) => {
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
