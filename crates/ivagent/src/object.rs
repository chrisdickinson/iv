//! [`OBJECT`]: an intrinsic that renders templates into an object of
//! strings, so data fits the input of the node after it.

use std::sync::Arc;

use async_trait::async_trait;
use indexmap::IndexMap;
use ivcore::{ActionContext, Emission, Intrinsic, OUT, Schema, Signature};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::link::LinkContext;
use crate::template::{Template, schema_of};

/// The intrinsic that renders an object.
pub const OBJECT: &str = "iv:object";

/// The arguments of [`OBJECT`]: a template for each field.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ObjectArgs {
    pub fields: IndexMap<String, Template>,
}

impl ObjectArgs {
    /// Returns the input the fields' templates imply together.
    pub fn input(&self) -> Schema {
        schema_of(self.fields.values())
    }

    /// Returns the object it emits: every field, a string.
    pub fn output(&self) -> Schema {
        Schema::object(
            self.fields
                .keys()
                .map(|field| (field.as_str(), Schema::string())),
        )
    }
}

struct RenderObject(ObjectArgs);

#[async_trait]
impl Intrinsic for RenderObject {
    fn signature(&self) -> Signature {
        Signature::direct(self.0.input(), self.0.output())
    }

    async fn run(&self, _ctx: ActionContext, input: Value) -> anyhow::Result<Vec<Emission>> {
        let mut object = Map::with_capacity(self.0.fields.len());
        for (field, template) in &self.0.fields {
            object.insert(field.clone(), Value::String(template.render(&input)?));
        }
        Ok(vec![Emission::new(OUT, Value::Object(object))])
    }

    /// Rendering changes nothing, so it's done again.
    async fn resume(&self, ctx: ActionContext, input: Value) -> anyhow::Result<Vec<Emission>> {
        self.run(ctx, input).await
    }
}

/// Constructs [`OBJECT`] from its fields.
pub(crate) fn object(args: &Value, _ctx: &LinkContext<'_>) -> anyhow::Result<Arc<dyn Intrinsic>> {
    let args: ObjectArgs = serde_json::from_value(args.clone())?;
    Ok(Arc::new(RenderObject(args)))
}
