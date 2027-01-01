#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexSessionUsageCursor {
    timestamp: i64,
    request_id: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexSessionUsageRequest {
    request_id: String,
    pub timestamp: i64,
    instance_id: String,
    instance_name: String,
    pub session_id: String,
    session_title: String,
    model: String,
    usage_plan: String,
    project_path: String,
    input_tokens: u64,
    cached_input_tokens: u64,
    pub output_tokens: u64,
    estimated_cost_usd: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_response_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_generation_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tokens_per_second: Option<f64>,
    #[serde(skip)]
    pricing_usage: CodexSessionUsagePricingGroup,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexSessionUsagePage {
    pub rows: Vec<CodexSessionUsageRequest>,
    next_cursor: Option<CodexSessionUsageCursor>,
}

impl CodexSessionUsagePage {
    pub fn apply_cost(
        &mut self,
        mut price: impl FnMut(&str, &CodexSessionUsagePricingGroup) -> Option<f64>,
    ) {
        for request in &mut self.rows {
            request.estimated_cost_usd = price(&request.model, &request.pricing_usage)
                .filter(|cost| cost.is_finite() && *cost >= 0.0);
        }
    }
}

const USAGE_PROJECT_GROUP: &str = "COALESCE(project_key,'')";

fn usage_filters(query: &CodexSessionUsageQuery) -> (String, Vec<rusqlite::types::Value>) {
    let mut conditions = String::from("WHERE 1=1");
    let mut params = Vec::new();
    for (operator, timestamp) in [(">=", query.from_timestamp), ("<=", query.to_timestamp)] {
        if let Some(timestamp) = timestamp {
            conditions.push_str(&format!(" AND timestamp {operator} ?"));
            params.push(timestamp.into());
        }
    }
    for (field, value) in [
        (
            "instance_id",
            query
                .instance_id
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty()),
        ),
        ("model", query.model.as_deref().filter(|v| !v.is_empty())),
        (
            if query.project_key.as_deref() == Some("") {
                USAGE_PROJECT_GROUP
            } else {
                "project_key"
            },
            query.project_key.as_deref(),
        ),
        (
            "session_id",
            query.session_id.as_deref().filter(|v| !v.is_empty()),
        ),
    ] {
        if let Some(value) = value {
            conditions.push_str(&format!(" AND {field} = ?"));
            params.push(value.to_owned().into());
        }
    }
    if let Some(plans) = &query.usage_plans {
        let operator = if query.exclude_usage_plans {
            "NOT IN"
        } else {
            "IN"
        };
        // SQLite also defines IN () as false and NOT IN () as true.
        let placeholders = vec!["?"; plans.len()].join(",");
        conditions.push_str(&format!(" AND usage_plan {operator} ({placeholders})"));
        params.extend(plans.iter().cloned().map(rusqlite::types::Value::Text));
    }
    (conditions, params)
}

fn usage_detail_source() -> String {
    // The live and backup tables can have different column orders after migration.
    let columns = "request_id,timestamp,instance_id,instance_name,session_id,model,service_tier,
                   input_tokens,cached_input_tokens,output_tokens,file_path,usage_plan";
    format!(
        "SELECT {columns} FROM session_usage_events
            WHERE file_path NOT IN (SELECT file_path FROM session_rewrite_state WHERE phase>=1)
         UNION ALL SELECT {columns} FROM session_rewrite_events
            WHERE file_path IN (SELECT file_path FROM session_rewrite_state WHERE phase>=1)"
    )
}

fn with_usage_projects(source: &str) -> String {
    format!(
        "SELECT u.*, p.project_key, COALESCE(p.project_path,'') AS project_path,
                COALESCE(p.session_title,'') AS session_title
         FROM ({source}) u LEFT JOIN session_usage_projects p USING(file_path)"
    )
}

fn query_usage_request_page(
    conn: &Connection,
    query: &CodexSessionUsageQuery,
    cursor: Option<&CodexSessionUsageCursor>,
    instance_names: &HashMap<String, String>,
) -> Result<CodexSessionUsagePage, String> {
    const PAGE_SIZE: usize = 50;
    let (mut conditions, mut params) = usage_filters(query);
    if let Some(cursor) = cursor {
        conditions.push_str(" AND timestamp <= ? AND (timestamp,request_id) < (?,?)");
        params.extend([
            cursor.timestamp.into(),
            cursor.timestamp.into(),
            cursor.request_id.clone().into(),
        ]);
    }
    let sql = format!(
        "SELECT request_id,timestamp,instance_id,instance_name,session_id,session_title,model,
                project_path,input_tokens,cached_input_tokens,output_tokens,service_tier,usage_plan
         FROM ({source}) {conditions}
         ORDER BY timestamp DESC,request_id DESC LIMIT {limit}",
        source = with_usage_projects(&usage_detail_source()),
        limit = PAGE_SIZE + 1,
    );
    let mut statement = conn.prepare(&sql).map_err(|error| error.to_string())?;
    let rows = statement
        .query_map(rusqlite::params_from_iter(params.iter()), |row| {
            let instance_id: String = row.get(2)?;
            let model: String = row.get(6)?;
            let input_tokens = row.get::<_, i64>(8)?.max(0) as u64;
            let cached_input_tokens = (row.get::<_, i64>(9)?.max(0) as u64).min(input_tokens);
            let output_tokens = row.get::<_, i64>(10)?.max(0) as u64;
            Ok(CodexSessionUsageRequest {
                request_id: row.get(0)?,
                timestamp: row.get(1)?,
                instance_name: match instance_names
                    .get(&instance_id)
                    .filter(|name| !name.trim().is_empty())
                {
                    Some(name) => name.clone(),
                    None => row.get(3)?,
                },
                instance_id,
                session_id: row.get(4)?,
                session_title: row.get(5)?,
                model,
                usage_plan: row.get(12)?,
                project_path: row.get(7)?,
                input_tokens,
                cached_input_tokens,
                output_tokens,
                estimated_cost_usd: None,
                first_response_ms: None,
                output_generation_ms: None,
                tokens_per_second: None,
                pricing_usage: CodexSessionUsagePricingGroup {
                    model: None,
                    service_tier: row
                        .get::<_, Option<String>>(11)?
                        .filter(|tier| !tier.is_empty()),
                    context_input_tokens: input_tokens,
                    input_tokens,
                    cached_input_tokens,
                    output_tokens,
                },
            })
        })
        .map_err(|error| error.to_string())?;
    let mut rows = rows
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| error.to_string())?;
    let next_cursor = if rows.len() > PAGE_SIZE {
        rows.pop();
        rows.last().map(|row| CodexSessionUsageCursor {
            timestamp: row.timestamp,
            request_id: row.request_id.clone(),
        })
    } else {
        None
    };
    Ok(CodexSessionUsagePage { rows, next_cursor })
}

fn usage_options(rows: &[CodexSessionUsageBreakdownRow]) -> Vec<CodexSessionUsageInstanceOption> {
    rows.iter()
        .map(|row| CodexSessionUsageInstanceOption {
            id: row.key.clone(),
            name: row.label.clone(),
        })
        .collect()
}

fn usage_filter_options(
    conn: &Connection,
    query: &CodexSessionUsageQuery,
    source: &str,
) -> Result<
    (
        Vec<CodexSessionUsageInstanceOption>,
        Vec<CodexSessionUsageInstanceOption>,
    ),
    String,
> {
    let scope = CodexSessionUsageQuery {
        model: None,
        project_key: None,
        session_id: None,
        ..query.clone()
    };
    let (conditions, params) = usage_filters(&scope);
    let models = format!(
        "SELECT model,model FROM ({source}) {conditions} GROUP BY model
         ORDER BY SUM(input_tokens)+SUM(output_tokens) DESC, model"
    );
    let projects = format!(
        "SELECT {USAGE_PROJECT_GROUP},MAX(project_path)
         FROM ({}) {conditions} GROUP BY {USAGE_PROJECT_GROUP}
         ORDER BY SUM(input_tokens)+SUM(output_tokens) DESC, {USAGE_PROJECT_GROUP}",
        with_usage_projects(source)
    );
    let read = |sql: &str| -> Result<Vec<CodexSessionUsageInstanceOption>, String> {
        let mut stmt = conn.prepare(sql).map_err(|error| error.to_string())?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(&params), |row| {
                Ok(CodexSessionUsageInstanceOption {
                    id: row.get(0)?,
                    name: row.get(1)?,
                })
            })
            .map_err(|error| error.to_string())?;
        rows.collect::<Result<_, _>>()
            .map_err(|error| error.to_string())
    };
    Ok((read(&models)?, read(&projects)?))
}
