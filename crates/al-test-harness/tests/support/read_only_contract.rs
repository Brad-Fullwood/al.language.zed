//! Company-bound GETs shared with the installed fixture's warm-up.
use serde_json::Value;
use std::future::Future;
use std::io;

pub fn customer_url(base: &str, company: &str) -> String {
    format!("{base}/alzed/contract/v1.0/companies({company})/liveCustomers?$top=1&$select=id")
}

pub fn work_url(base: &str, company: &str, rows: u32) -> String {
    format!("{base}/alzed/contract/v1.0/companies({company})/liveWork?$top={rows}")
}

pub fn fixture_rows(body: &Value) -> Option<&[Value]> {
    body["value"]
        .as_array()
        .map(Vec::as_slice)
        .filter(|rows| !rows.is_empty())
}

// Accept only a GET operation. No publisher, debugger, CLI or retry on 404.
// Never propagate a transport error (it can contain the full request URL).
pub async fn check<F: Future<Output = Option<Value>>>(
    base: &str,
    company: &str,
    name: &str,
    mut get: impl FnMut(String) -> F,
) -> io::Result<()> {
    let metadata = get(format!("{base}/v2.0/companies({company})?$select=id,name"))
        .await
        .ok_or_else(|| io::Error::other("company metadata GET failed"))?;
    if metadata["id"] != company
        || metadata["name"] != name
        || metadata.get("@odata.nextLink").is_some()
    {
        return Err(io::Error::other("company metadata mismatch"));
    }
    for (url, field, error) in [
        (
            customer_url(base, company),
            "id",
            "liveCustomers baseline failed",
        ),
        (
            work_url(base, company, 1),
            "number",
            "liveWork baseline failed",
        ),
    ] {
        let body = get(url).await.ok_or_else(|| io::Error::other(error))?;
        if !matches!(fixture_rows(&body), Some([row]) if !row[field].is_null())
            || body.get("@odata.nextLink").is_some()
        {
            return Err(io::Error::other(error));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn only_company_and_installed_fixture_gets_in_order() {
        let mut calls = Vec::new();
        let mut replies = [
            Some(json!({"id":"key","name":"chosen"})),
            Some(json!({"value":[{"id":"sample"}]})),
            Some(json!({"value":[{"number":1}]})),
        ]
        .into_iter();
        check("api", "key", "chosen", |url| {
            calls.push(url);
            std::future::ready(replies.next().unwrap())
        })
        .await
        .unwrap();
        assert_eq!(
            calls,
            [
                "api/v2.0/companies(key)?$select=id,name",
                "api/alzed/contract/v1.0/companies(key)/liveCustomers?$top=1&$select=id",
                "api/alzed/contract/v1.0/companies(key)/liveWork?$top=1",
            ]
        );
    }

    #[tokio::test]
    async fn failed_or_ambiguous_reads_stop_without_fallback_or_data_in_errors() {
        for (index, bad) in [
            (0, None),
            (0, Some(json!({"id":"wrong","name":"chosen"}))),
            (0, Some(json!({"id":"key","name":"wrong"}))),
            (
                0,
                Some(json!({"id":"key","name":"chosen","@odata.nextLink":"more"})),
            ),
            (1, None),
            (1, Some(json!({"value":[]}))),
            (1, Some(json!({"value":[null]}))),
            (1, Some(json!({"value":[{"number":1}]}))),
            (2, None),
            (
                2,
                Some(json!({"value":[{"number":1}],"@odata.nextLink":"more"})),
            ),
            (2, Some(json!({"value":[{},{}]}))),
        ] {
            let mut replies = [
                Some(json!({"id":"key","name":"chosen"})),
                Some(json!({"value":[{"id":"sample"}]})),
                Some(json!({"value":[{"number":1}]})),
            ];
            replies[index] = bad;
            let mut replies = replies.into_iter().take(index + 1);
            let err = check("api", "key", "chosen", |_| {
                std::future::ready(replies.next().unwrap())
            })
            .await
            .unwrap_err();
            assert_eq!(replies.len(), 0);
            assert!(matches!(
                err.to_string().as_str(),
                "company metadata GET failed"
                    | "company metadata mismatch"
                    | "liveCustomers baseline failed"
                    | "liveWork baseline failed"
            ));
        }
    }
}
