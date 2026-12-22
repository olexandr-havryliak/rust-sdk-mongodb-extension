use bson::Document;
use extension_sdk_mongodb::{
    planner::StageHooks, ExtensionError, ExtensionResult, StageContext, TransformStage,
};

struct Add;

impl TransformStage for Add {
    const NAME: &'static str = "$sdkTyped";
    const HOOKS: StageHooks = StageHooks {
        query_shape: Some(|args, options| {
            Ok(
                bson::doc! {"add":options.literal(args.get("add").ok_or_else(||ExtensionError::BadValue("missing add".into()))?)?},
            )
        }),
        ..StageHooks::DEFAULT
    };
    type Args = i32;
    fn parse(args: Document) -> ExtensionResult<i32> {
        args.get_i32("add")
            .map_err(|_| ExtensionError::BadValue("add must be an integer".into()))
    }
    fn transform(
        mut input: Document,
        add: &i32,
        ctx: &mut StageContext,
    ) -> ExtensionResult<Document> {
        ctx.check_interrupt()?;
        let id = input
            .get_i32("_id")
            .map_err(|_| ExtensionError::BadValue("expected integer id".into()))?;
        let sum = id
            .checked_add(*add)
            .ok_or_else(|| ExtensionError::BadValue("sum overflow".into()))?;
        input.insert("sum", sum);
        ctx.metrics().inc("mapped", 1);
        Ok(input)
    }
}
extension_sdk_mongodb::export_transform_stage_type!("$sdkTyped", false, Add);

#[cfg(test)]
mod tests {
    use super::*;
    use bson::doc;
    #[test]
    fn add_preserves_fields() {
        let row = doc! {"_id":2,"v":"b"};
        assert_eq!(
            Add::transform(row, &4, &mut StageContext::new()).unwrap(),
            doc! {"_id":2,"v":"b","sum":6}
        );
    }
    #[test]
    fn overflow_is_error() {
        assert!(Add::transform(doc! {"_id":i32::MAX}, &1, &mut StageContext::new()).is_err())
    }
    #[test]
    fn add_requires_integer() {
        assert!(Add::parse(doc! {"add":"1"}).is_err())
    }
}
