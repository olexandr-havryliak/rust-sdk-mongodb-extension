use bson::Document;
use extension_sdk_mongodb::window::WindowSpec;

fn reverse(args: Document) -> Result<WindowSpec, String> {
    let limit = args
        .get_i32("limit")
        .ok()
        .filter(|n| *n > 0)
        .ok_or("expected positive limit")?;
    Ok(WindowSpec {
        limit: limit as usize,
        max_bytes: 1024 * 1024,
        finish: Box::new(|mut rows, ctx| {
            ctx.check_interrupt()?;
            rows.reverse();
            Ok(rows)
        }),
    })
}
extension_sdk_mongodb::export_window_stage!("$sdkReverse", reverse);

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_zero() {
        assert!(reverse(bson::doc! {"limit":0}).is_err())
    }
    #[test]
    fn rejects_negative() {
        assert!(reverse(bson::doc! {"limit":-1}).is_err())
    }
    #[test]
    fn retains_limit() {
        assert_eq!(reverse(bson::doc! {"limit":3}).unwrap().limit, 3)
    }
}
