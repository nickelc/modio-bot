use diesel::prelude::*;
use diesel::sql_types::Text;
use tokio::task::block_in_place;

use super::types::{ApiAccessOptions, GameId};
use super::{DbPool, Result, schema};

#[derive(Debug, Insertable)]
#[diesel(table_name = schema::games)]
pub struct Game {
    pub id: GameId,
    pub name: String,
    pub name_id: String,
    pub api_access_options: ApiAccessOptions,
}

#[derive(Clone)]
pub struct Autocompletion {
    pub pool: DbPool,
}

impl Autocompletion {
    pub fn replace_games(&self, records: &[Game]) -> Result<()> {
        let conn = &mut self.pool.get()?;

        block_in_place(|| {
            use diesel::result::Error;
            use schema::games::dsl::*;

            conn.transaction::<_, Error, _>(|conn| {
                let ids = records.iter().map(|r| r.id).collect::<Vec<_>>();
                let filter = games.filter(id.ne_all(ids));
                let num = diesel::delete(filter).execute(conn)?;
                if num > 0 {
                    tracing::info!("Deleted {num} games.");
                }

                let num = diesel::replace_into(games).values(records).execute(conn)?;
                tracing::info!("Replaced {num} games.");
                Ok(())
            })?;

            Ok(())
        })
    }

    pub fn games_by_name(&self, value: &str) -> Result<Vec<(GameId, String)>> {
        use schema::games::dsl::*;

        let conn = &mut self.pool.get()?;

        let result = games
            .select((id, name))
            .filter(name.like(format!("{value}%")).and(autocomplete.eq(true)))
            .limit(25)
            .load(conn)?;

        Ok(result)
    }

    pub fn games_by_name_id(&self, value: &str) -> Result<Vec<(GameId, String)>> {
        use schema::games::dsl::*;

        let conn = &mut self.pool.get()?;

        let result = games
            .select((id, "@".into_sql::<Text>().concat(name_id)))
            .filter(name_id.like(format!("{value}%")).and(autocomplete.eq(true)))
            .limit(25)
            .load(conn)?;

        Ok(result)
    }
}
