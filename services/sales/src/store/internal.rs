//! An order of the company for itself, saved and confirmed in one transaction.
use super::{Mutation, SavedOrder, Store, duplicate_key, issued::Paper};
use crate::domain::Draft;
use mongodb::{
    ClientSession,
    error::Error,
    options::{ReadConcern, WriteConcern},
};
use nabs_identity::Scope;

impl Store {
    /// The confirmed order. Repeating the command finds it; a conflict means that its ID names
    /// something else.
    pub(crate) async fn create_internal(
        &self,
        scope: Scope,
        draft: &Draft,
        letterhead: Option<u32>,
        traceparent: Option<String>,
    ) -> Result<Mutation, Error> {
        self.initialize_order_sequence(scope).await?;
        let created = self
            .database()
            .client()
            .start_session()
            .await?
            .start_transaction()
            .read_concern(ReadConcern::snapshot())
            .write_concern(WriteConcern::majority())
            .and_run((self, traceparent), |session, context| {
                let (store, trace) = (context.0, context.1.clone());
                Box::pin(store.create_internal_once(session, scope, draft, letterhead, trace))
            })
            .await;
        match created {
            Ok(order) => return Ok(Mutation::Saved(Box::new(order.view()))),
            Err(error) if duplicate_key(&error) => {}
            Err(error) => return Err(error),
        }
        let title = |order: &Draft| order.offer().lines()[0].name().to_owned();
        Ok(match self.get(scope, draft.id).await? {
            Some(saved)
                if saved.draft.is_internal()
                    && saved.created_by == scope.actor.to_string()
                    && title(&saved.draft) == title(draft) =>
            {
                Mutation::Saved(Box::new(saved.view()))
            }
            _ => Mutation::Conflict,
        })
    }

    async fn create_internal_once(
        &self,
        session: &mut ClientSession,
        scope: Scope,
        draft: &Draft,
        letterhead: Option<u32>,
        traceparent: Option<String>,
    ) -> Result<SavedOrder, Error> {
        let number = self.next_order_number(session, scope).await?;
        let mut order = SavedOrder::converted(scope, draft.clone());
        order.confirm_new(scope, (draft.id, letterhead), traceparent, number)?;
        self.orders
            .insert_one(&order)
            .session(&mut *session)
            .await?;
        self.issue_paper(session, scope, Paper::Order(&order))
            .await?;
        Ok(order)
    }
}
