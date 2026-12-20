//! Call a configured decision alias using OpenAI HTTP request and response shapes.

use reqwest::{Client, Url};
use serde_json::{Value, json};
use std::{error::Error, fs, time::Duration};

async fn post(
    client: &Client,
    base: &Url,
    path: &str,
    key: &str,
    request: Value,
) -> Result<Value, Box<dyn Error>> {
    let response = client
        .post(base.join(path)?)
        .bearer_auth(key)
        .json(&request)
        .send()
        .await?
        .error_for_status()?;
    Ok(response.json().await?)
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<String> = std::env::args().collect();
    let [_, base, alias, key_file] = args.as_slice() else {
        return Err("usage: decision_openai ROUTER_V1_URL ALIAS ROUTER_KEY_FILE".into());
    };
    let base = Url::parse(&format!("{}/", base.trim_end_matches('/')))?;
    let key = fs::read_to_string(key_file)?;
    let client = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .timeout(Duration::from_secs(20))
        .build()?;

    let chat = post(
        &client,
        &base,
        "chat/completions",
        key.trim(),
        json!({
            "model":alias,
            "messages":[
                {"role":"system","content":"Decide using only the supplied color."},
                {"role":"user","content":"The label is green. Is the label green?"}
            ]
        }),
    )
    .await?;
    let chat_answer = chat["choices"][0]["message"]["content"]
        .as_str()
        .ok_or("Chat Completions did not return decision text")?;

    let response = post(
        &client,
        &base,
        "responses",
        key.trim(),
        json!({
            "model":alias,
            "instructions":"Decide using only the supplied color.",
            "input":"The label is blue. Select its color and determine whether it is green.",
            "text":{"format":{"type":"json_schema","name":"label_decision","strict":true,
                "schema":{
                    "type":"object","additionalProperties":false,
                    "required":["is_green","color"],
                    "properties":{
                        "is_green":{"type":"boolean","description":"Whether the given label is green."},
                        "color":{"type":"string","enum":["green","blue"],"description":"The label color."}
                    }
                }
            }}
        }),
    )
    .await?;
    let text = response["output"][0]["content"][0]["text"]
        .as_str()
        .ok_or("Responses did not return decision text")?;
    let structured: Value = serde_json::from_str(text)?;
    if chat["model"].as_str() != Some(alias) || response["model"].as_str() != Some(alias) {
        return Err("The Router returned a different model alias".into());
    }
    println!(
        "{}",
        json!({"chat":chat_answer,"responses":structured,"model":alias})
    );
    Ok(())
}
