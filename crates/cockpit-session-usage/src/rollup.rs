const SESSION_USAGE_ROLLUP: usage_rollup::Rollup = usage_rollup::Rollup {
    source: "session_usage_events",
    prefix: "session_usage_v3",
    width: 60,
    dimensions: &[
        "instance_id",
        "instance_name",
        "model",
        "file_path",
        "session_id",
        "service_tier",
        "pricing_band",
        "usage_plan",
    ],
    metrics: &[
        usage_rollup::Metric {
            name: "context_input_tokens",
            expression: "MAX($input_tokens,0)",
            real: false,
        },
        usage_rollup::Metric {
            name: "input_tokens",
            expression: "MAX($input_tokens,0)",
            real: false,
        },
        usage_rollup::Metric {
            name: "cached_input_tokens",
            expression: "MAX($cached_input_tokens,0)",
            real: false,
        },
        usage_rollup::Metric {
            name: "output_tokens",
            expression: "MAX($output_tokens,0)",
            real: false,
        },
    ],
};

// The desktop chooses model-specific rates. Keep requests on opposite sides
// of either rate boundary separate, including for aliases and remote reports.
fn ensure_pricing_columns(
    conn: &Connection,
    source: &str,
    old_prefix: &str,
) -> rusqlite::Result<bool> {
    let has_column = |name: &str| {
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_xinfo(?1) WHERE name=?2)",
            [source, name],
            |row| row.get::<_, bool>(0),
        )
    };
    let had_tier = has_column("service_tier")?;
    if !had_tier {
        conn.execute_batch(&format!("ALTER TABLE {source} ADD COLUMN service_tier TEXT"))?;
    }
    if !has_column("pricing_band")? {
        conn.execute_batch(&format!(
            "ALTER TABLE {source} ADD COLUMN pricing_band INTEGER GENERATED ALWAYS AS (
                CASE WHEN input_tokens > 272000 THEN 2
                     WHEN input_tokens >= 200000 THEN 1 ELSE 0 END
             ) VIRTUAL"
        ))?;
        // v2 merged requests across the Grok threshold. Only discard derived
        // data. Reports read original events until incremental backfill finishes.
        drop_session_rollup(conn, old_prefix)?;
    }
    Ok(had_tier)
}

fn drop_session_rollup(conn: &Connection, prefix: &str) -> rusqlite::Result<()> {
    conn.execute_batch(&format!(
        "DROP TRIGGER IF EXISTS {prefix}_insert;
         DROP TRIGGER IF EXISTS {prefix}_before_update;
         DROP TRIGGER IF EXISTS {prefix}_after_update;
         DROP TRIGGER IF EXISTS {prefix}_delete;
         DROP TABLE IF EXISTS {prefix}_members;
         DROP TABLE IF EXISTS {prefix}_buckets;
         DROP TABLE IF EXISTS {prefix}_state;"
    ))
}

#[derive(Clone)]
struct UsageBreakdowns {
    totals: CodexSessionUsageTotals,
    by_model: Vec<CodexSessionUsageBreakdownRow>,
    by_plan: Vec<CodexSessionUsageBreakdownRow>,
    by_instance: Vec<CodexSessionUsageBreakdownRow>,
    by_project: Vec<CodexSessionUsageBreakdownRow>,
    by_day: Vec<CodexSessionUsageBreakdownRow>,
    by_hour: Vec<CodexSessionUsageBreakdownRow>,
}

#[derive(Default)]
struct BreakdownBucket {
    amounts: CodexSessionUsageTotals,
    label: String,
    pricing:
        std::collections::BTreeMap<(String, Option<String>, u8), CodexSessionUsagePricingGroup>,
}

fn add_usage_amounts(
    amounts: &mut CodexSessionUsageTotals,
    pricing: &CodexSessionUsagePricingGroup,
    requests: u64,
) {
    amounts.input_tokens = amounts.input_tokens.saturating_add(pricing.input_tokens);
    amounts.cached_input_tokens = amounts
        .cached_input_tokens
        .saturating_add(pricing.cached_input_tokens);
    amounts.output_tokens = amounts.output_tokens.saturating_add(pricing.output_tokens);
    amounts.total_tokens = amounts.input_tokens.saturating_add(amounts.output_tokens);
    amounts.request_count = amounts.request_count.saturating_add(requests);
}

impl BreakdownBucket {
    fn add(
        &mut self,
        label: &str,
        model: Option<&str>,
        usage: &CodexSessionUsagePricingGroup,
        requests: u64,
        band: u8,
    ) {
        if label > self.label.as_str() {
            self.label = label.to_owned();
        }
        add_usage_amounts(&mut self.amounts, usage, requests);
        if let Some(model) = model {
            let service_tier = usage.service_tier.clone();
            let price = self
                .pricing
                .entry((model.to_owned(), service_tier.clone(), band))
                .or_insert_with(|| CodexSessionUsagePricingGroup {
                    model: Some(model.to_owned()),
                    service_tier,
                    context_input_tokens: 0,
                    input_tokens: 0,
                    cached_input_tokens: 0,
                    output_tokens: 0,
                });
            price.context_input_tokens = price.context_input_tokens.max(usage.context_input_tokens);
            price.input_tokens = price.input_tokens.saturating_add(usage.input_tokens);
            price.cached_input_tokens = price
                .cached_input_tokens
                .saturating_add(usage.cached_input_tokens);
            price.output_tokens = price.output_tokens.saturating_add(usage.output_tokens);
        }
    }

    fn into_row(self, key: String) -> CodexSessionUsageBreakdownRow {
        CodexSessionUsageBreakdownRow {
            key,
            label: self.label,
            input_tokens: self.amounts.input_tokens,
            cached_input_tokens: self.amounts.cached_input_tokens,
            output_tokens: self.amounts.output_tokens,
            total_tokens: self.amounts.total_tokens,
            request_count: self.amounts.request_count,
            estimated_cost_usd: None,
            pricing_usage: self.pricing.into_values().collect(),
        }
    }
}

fn rows_by_tokens(buckets: HashMap<String, BreakdownBucket>) -> Vec<CodexSessionUsageBreakdownRow> {
    let mut rows = buckets
        .into_iter()
        .map(|(key, bucket)| bucket.into_row(key))
        .collect::<Vec<_>>();
    rows.sort_by(|left, right| {
        right
            .total_tokens
            .cmp(&left.total_tokens)
            .then_with(|| left.key.cmp(&right.key))
    });
    rows
}

fn query_usage_breakdowns(
    conn: &Connection,
    source: &str,
    where_sql: &str,
    params: &[rusqlite::types::Value],
    include_projects: bool,
    include_hour: bool,
) -> Result<UsageBreakdowns, String> {
    let (project, project_group) = if include_projects {
        ("COALESCE(project_key,''),MAX(project_path)", ",COALESCE(project_key,'')")
    } else {
        ("'',''", "")
    };
    let (hour, hour_group) = if include_hour {
        ("(timestamp / 3600) * 3600", ",hour_bucket")
    } else {
        ("0", "")
    };
    // Keep pricing tiers and short/long context separate while reducing what
    // must cross from SQLite into Rust, especially for long time ranges.
    let sql = format!(
        "SELECT CASE WHEN timestamp<=0 THEN '' ELSE COALESCE(date(timestamp,'unixepoch','localtime'),'') END AS day,
                {hour} AS hour_bucket, instance_id, MAX(instance_name), model, service_tier,
                MAX(context_input_tokens), SUM(input_tokens), SUM(cached_input_tokens),
                SUM(output_tokens), SUM(request_count), {project}, CAST(pricing_band AS INTEGER), usage_plan
         FROM ({source}) {where_sql}
         GROUP BY day{hour_group}, instance_id, model, service_tier, pricing_band, usage_plan{project_group}"
    );
    let mut statement = conn.prepare(&sql).map_err(|error| error.to_string())?;
    let mut rows = statement
        .query(rusqlite::params_from_iter(params))
        .map_err(|error| error.to_string())?;
    let mut totals = CodexSessionUsageTotals::default();
    let mut by_model = HashMap::<String, BreakdownBucket>::new();
    let mut by_plan = HashMap::<String, BreakdownBucket>::new();
    let mut by_instance = HashMap::<String, BreakdownBucket>::new();
    let mut by_project = HashMap::<String, BreakdownBucket>::new();
    let mut by_day = std::collections::BTreeMap::<String, BreakdownBucket>::new();
    let mut by_hour = std::collections::BTreeMap::<i64, BreakdownBucket>::new();
    while let Some(row) = rows.next().map_err(|error| error.to_string())? {
        let read = || -> rusqlite::Result<_> {
            let usage = CodexSessionUsagePricingGroup {
                model: None,
                service_tier: row
                    .get::<_, Option<String>>(5)?
                    .filter(|tier| !tier.is_empty()),
                context_input_tokens: row.get::<_, i64>(6)?.max(0) as u64,
                input_tokens: row.get::<_, i64>(7)?.max(0) as u64,
                cached_input_tokens: row.get::<_, i64>(8)?.max(0) as u64,
                output_tokens: row.get::<_, i64>(9)?.max(0) as u64,
            };
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                usage,
                row.get::<_, i64>(10)?.max(0) as u64,
                row.get::<_, String>(11)?,
                row.get::<_, String>(12)?,
                row.get::<_, u8>(13)?,
                row.get::<_, String>(14)?,
            ))
        };
        let (day, hour, instance, name, model, usage, requests, project, path, band, plan) =
            read().map_err(|error| error.to_string())?;
        let priced = Some(model.as_str());
        add_usage_amounts(&mut totals, &usage, requests);
        by_model
            .entry(model.clone())
            .or_default()
            .add(&model, priced, &usage, requests, band);
        by_plan
            .entry(plan.clone())
            .or_default()
            .add(&plan, priced, &usage, requests, band);
        by_instance.entry(instance).or_default().add(
            &name,
            priced.filter(|_| include_projects),
            &usage,
            requests,
            band,
        );
        if include_projects {
            by_project
                .entry(project)
                .or_default()
                .add(&path, priced, &usage, requests, band);
        }

        by_day
            .entry(day.clone())
            .or_default()
            .add(&day, priced, &usage, requests, band);
        if include_hour && hour > 0 {
            by_hour
                .entry(hour)
                .or_default()
                .add("", priced, &usage, requests, band);
        }
    }
    let mut by_model = rows_by_tokens(by_model);
    for row in &mut by_model {
        for group in &mut row.pricing_usage {
            group.model = None;
        }
    }

    Ok(UsageBreakdowns {
        totals,
        by_model,
        by_plan: rows_by_tokens(by_plan),
        by_instance: rows_by_tokens(by_instance),
        by_project: rows_by_tokens(by_project),
        by_day: by_day
            .into_iter()
            .rev()
            .map(|(key, bucket)| bucket.into_row(key))
            .collect(),
        by_hour: by_hour
            .into_iter()
            .map(|(key, mut bucket)| {
                let key = key.to_string();
                bucket.label.clone_from(&key);
                bucket.into_row(key)
            })
            .collect(),
    })
}
