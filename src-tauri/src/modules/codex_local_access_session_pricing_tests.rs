//! Regression tests for session cost estimates and pricing migrations.
use super::*;

fn compute_effective_unit_prices(
    pricing: &CodexLocalAccessModelPricing,
    model_id: &str,
    usage: Option<&UsageCapture>,
    service_tier: Option<&str>,
) -> CodexLocalAccessPrice {
    compute_effective_unit_prices_at(pricing, model_id, usage, service_tier, 1_700_000_000_000)
}

#[test]
fn resolves_default_model_pricing_by_tier_and_context_band() {
    let short_usage = UsageCapture {
        input_tokens: 272_000,
        output_tokens: 1,
        total_tokens: 272_001,
        cached_tokens: 0,
        reasoning_tokens: 0,
        token_breakdown: None,
    };
    let long_usage = UsageCapture {
        input_tokens: 272_001,
        ..short_usage.clone()
    };

    let short =
        resolve_effective_model_pricing(None, Some("gpt-5.5"), Some(&short_usage), None)
            .expect("gpt-5.5 standard short pricing");
    assert_eq!(short.input_usd_per_million, 5.0);
    assert_eq!(short.output_usd_per_million, 30.0);
    assert_eq!(short.cached_input_usd_per_million, Some(0.5));

    // session long-context (above-272k): input x2, cache x2, output x1.5
    let long = resolve_effective_model_pricing(None, Some("gpt-5.5"), Some(&long_usage), None)
        .expect("gpt-5.5 standard long pricing");
    assert_eq!(long.input_usd_per_million, 10.0);
    assert_eq!(long.output_usd_per_million, 45.0);
    assert_eq!(long.cached_input_usd_per_million, Some(1.0));

    // The selected rate uses this model's configured Fast prices, then
    // applies the long-context multipliers.
    let gpt_55_base = resolve_base_model_pricing(None, "gpt-5.5")
        .expect("gpt-5.5 base pricing");
    let priority = resolve_effective_model_pricing(
        None,
        Some("gpt-5.5"),
        Some(&long_usage),
        Some("priority"),
    )
    .expect("gpt-5.5 priority long pricing");
    assert_eq!(
        priority.input_usd_per_million,
        gpt_55_base.priority_input_usd_per_million.unwrap()
            * CODEX_LOCAL_ACCESS_LONG_CONTEXT_INPUT_MULTIPLIER
    );
    assert_eq!(
        priority.output_usd_per_million,
        gpt_55_base.priority_output_usd_per_million.unwrap()
            * CODEX_LOCAL_ACCESS_LONG_CONTEXT_OUTPUT_MULTIPLIER
    );
    assert_eq!(
        priority.cached_input_usd_per_million,
        Some(
            gpt_55_base.priority_cached_input_usd_per_million.unwrap()
                * CODEX_LOCAL_ACCESS_LONG_CONTEXT_CACHE_MULTIPLIER
        )
    );

    // non-5.4/5.5 models do not apply long-context multipliers
    let mini_long =
        resolve_effective_model_pricing(None, Some("gpt-5.4-mini"), Some(&long_usage), None)
            .expect("gpt-5.4-mini standard long pricing");
    assert_eq!(mini_long.input_usd_per_million, 0.75);
    assert_eq!(mini_long.output_usd_per_million, 4.5);

    // Available 5.6 models keep default book prices.
    let sol =
        resolve_effective_model_pricing(None, Some("gpt-5.6-sol"), Some(&short_usage), None)
            .expect("gpt-5.6-sol pricing");
    assert_eq!(sol.input_usd_per_million, 4.0);
    assert_eq!(sol.cached_input_usd_per_million, Some(0.4));
    assert_eq!(sol.output_usd_per_million, 20.0);
    for model in ["gpt-5.6", "gpt-5.6-sol"] {
        let long = resolve_effective_model_pricing(None, Some(model), Some(&long_usage), None)
            .expect("gpt-5.6 long-context pricing");
        assert_eq!(long.input_usd_per_million, 8.0);
        assert_eq!(long.cached_input_usd_per_million, Some(0.8));
        assert_eq!(long.output_usd_per_million, 30.0);
        let fast = resolve_effective_model_pricing(
            None,
            Some(model),
            Some(&short_usage),
            Some("priority"),
        )
        .expect("gpt-5.6 fast pricing");
        assert_eq!(fast.input_usd_per_million, 8.0);
        assert_eq!(fast.cached_input_usd_per_million, Some(0.8));
        assert_eq!(fast.output_usd_per_million, 40.0);
        let fast_long = resolve_effective_model_pricing(
            None,
            Some(model),
            Some(&long_usage),
            Some("priority"),
        )
        .expect("gpt-5.6 fast long-context pricing");
        assert_eq!(fast_long.input_usd_per_million, 16.0);
        assert_eq!(fast_long.cached_input_usd_per_million, Some(1.6));
        assert_eq!(fast_long.output_usd_per_million, 60.0);
    }
    let terra =
        resolve_effective_model_pricing(None, Some("gpt-5.6-terra"), Some(&short_usage), None)
            .expect("gpt-5.6-terra pricing");
    assert_eq!(terra.input_usd_per_million, 2.0);
    assert_eq!(terra.output_usd_per_million, 12.0);
    assert_eq!(terra.cached_input_usd_per_million, Some(0.2));
    let luna =
        resolve_effective_model_pricing(None, Some("gpt-5.6-luna"), Some(&short_usage), None)
            .expect("gpt-5.6-luna pricing");
    assert_eq!(luna.input_usd_per_million, 0.2);
    assert_eq!(luna.output_usd_per_million, 1.2);
    assert_eq!(luna.cached_input_usd_per_million, Some(0.02));

    let astra =
        resolve_effective_model_pricing(None, Some("gpt-6-astra"), Some(&short_usage), None)
            .expect("gpt-6-astra pricing");
    assert_eq!(astra.input_usd_per_million, 10.0);
    assert_eq!(astra.output_usd_per_million, 50.0);
    assert_eq!(astra.cached_input_usd_per_million, Some(1.0));

    let astra_long = resolve_effective_model_pricing(
        None,
        Some("gpt-6-astra"),
        Some(&long_usage),
        Some("priority"),
    )
    .expect("gpt-6-astra priority long pricing");
    assert_eq!(astra_long.input_usd_per_million, 40.0);
    assert_eq!(astra_long.output_usd_per_million, 150.0);
    assert_eq!(astra_long.cached_input_usd_per_million, Some(4.0));

    // GPT-6 Sol / Luna keep official short-context rates (2 / 0.2 / 10, 0.1 / 0.01 / 0.5).
    let sol =
        resolve_effective_model_pricing(None, Some("gpt-6-sol"), Some(&short_usage), None)
            .expect("gpt-6-sol pricing");
    assert_eq!(sol.input_usd_per_million, 2.0);
    assert_eq!(sol.output_usd_per_million, 10.0);
    assert_eq!(sol.cached_input_usd_per_million, Some(0.2));
    let luna =
        resolve_effective_model_pricing(None, Some("gpt-6-luna"), Some(&short_usage), None)
            .expect("gpt-6-luna pricing");
    assert_eq!(luna.input_usd_per_million, 0.1);
    assert_eq!(luna.output_usd_per_million, 0.5);
    assert_eq!(luna.cached_input_usd_per_million, Some(0.01));

    // Long context (>272k) applies the official multipliers: sol 2 -> 4 / 0.2 -> 0.4 / 10 -> 15,
    // priority sol 4 -> 8 / 0.4 -> 0.8 / 20 -> 30.
    let sol_long =
        resolve_effective_model_pricing(None, Some("gpt-6-sol"), Some(&long_usage), None)
            .expect("gpt-6-sol long pricing");
    assert_eq!(sol_long.input_usd_per_million, 4.0);
    assert_eq!(sol_long.output_usd_per_million, 15.0);
    assert_eq!(sol_long.cached_input_usd_per_million, Some(0.4));
    let sol_priority_long = resolve_effective_model_pricing(
        None,
        Some("gpt-6-sol"),
        Some(&long_usage),
        Some("priority"),
    )
    .expect("gpt-6-sol priority long pricing");
    assert_eq!(sol_priority_long.input_usd_per_million, 8.0);
    assert_eq!(sol_priority_long.output_usd_per_million, 30.0);
    assert_eq!(sol_priority_long.cached_input_usd_per_million, Some(0.8));
    // luna long context: 0.1 -> 0.2 / 0.01 -> 0.02 / 0.5 -> 0.75,
    // priority long: 0.2 -> 0.4 / 0.02 -> 0.04 / 1 -> 1.5.
    let luna_long =
        resolve_effective_model_pricing(None, Some("gpt-6-luna"), Some(&long_usage), None)
            .expect("gpt-6-luna long pricing");
    assert_eq!(luna_long.input_usd_per_million, 0.2);
    assert_eq!(luna_long.output_usd_per_million, 0.75);
    assert_eq!(luna_long.cached_input_usd_per_million, Some(0.02));
    let luna_priority_long = resolve_effective_model_pricing(
        None,
        Some("gpt-6-luna"),
        Some(&long_usage),
        Some("priority"),
    )
    .expect("gpt-6-luna priority long pricing");
    assert_eq!(luna_priority_long.input_usd_per_million, 0.4);
    assert_eq!(luna_priority_long.output_usd_per_million, 1.5);
    assert_eq!(luna_priority_long.cached_input_usd_per_million, Some(0.04));
}

#[test]
fn estimates_session_cost_using_request_tier_and_context_size() {
    let explicit_fast = model_pricing(
        "fixture-model",
        Some(CODEX_LOCAL_ACCESS_LONG_CONTEXT_THRESHOLD_TOKENS),
        codex_price(2.0, 0.5, 8.0),
        None,
        Some(codex_price(3.0, 0.25, 10.0)),
        None,
    );
    let short_context = UsageCapture {
        input_tokens: CODEX_LOCAL_ACCESS_LONG_CONTEXT_THRESHOLD_TOKENS,
        output_tokens: 0,
        total_tokens: CODEX_LOCAL_ACCESS_LONG_CONTEXT_THRESHOLD_TOKENS,
        cached_tokens: 0,
        reasoning_tokens: 0,
        token_breakdown: None,
    };
    let fast_price = compute_effective_unit_prices(
        &explicit_fast,
        "fixture-model",
        Some(&short_context),
        Some("fast"),
    );
    assert_eq!(fast_price.input_usd_per_million, 3.0);
    assert_eq!(fast_price.cached_input_usd_per_million, 0.25);
    assert_eq!(fast_price.output_usd_per_million, 10.0);
    assert_ne!(fast_price.input_usd_per_million, explicit_fast.input_usd_per_million * 2.0);

    let fallback_fast_price = compute_effective_unit_prices(
        &model_pricing(
            "fallback-fixture-model",
            None,
            codex_price(2.0, 0.5, 8.0),
            None,
            None,
            None,
        ),
        "fallback-fixture-model",
        Some(&short_context),
        Some("priority"),
    );
    assert_eq!(fallback_fast_price.input_usd_per_million, 4.0);
    assert_eq!(fallback_fast_price.cached_input_usd_per_million, 1.0);
    assert_eq!(fallback_fast_price.output_usd_per_million, 16.0);

    let fast_pricing = selected_model_pricing(&explicit_fast, fast_price);
    let fixture_cost = calculate_usage_cost_usd_from_tokens(1_000, 500, 400, &fast_pricing);
    assert!((fixture_cost - 0.0069).abs() < 1e-12);

    // The request context controls the selected long-context unit rates.
    let long_context = UsageCapture {
        input_tokens: CODEX_LOCAL_ACCESS_LONG_CONTEXT_THRESHOLD_TOKENS + 1,
        ..short_context.clone()
    };
    let long_fast_price = compute_effective_unit_prices(
        &explicit_fast,
        "fixture-model",
        Some(&long_context),
        Some("priority"),
    );
    assert_eq!(long_fast_price.input_usd_per_million, 6.0);
    assert_eq!(long_fast_price.cached_input_usd_per_million, 0.5);
    assert_eq!(long_fast_price.output_usd_per_million, 15.0);

    // Public estimator checks stay relational to the configured price
    // book so rate updates do not become frozen test values.
    let configured_model = default_model_pricing_presets()
        .into_iter()
        .find(|pricing| pricing.long_context_threshold_tokens.is_some())
        .expect("a configured long-context model");
    let model = configured_model.model_id.as_str();
    let standard = try_estimate_model_token_cost_usd_for_service_tier(
        model,
        None,
        1,
        100,
        25,
        20,
    )
    .expect("standard estimate");
    assert_eq!(standard, calculate_usage_cost_usd_from_tokens(100, 20, 25, &configured_model));
    for tier in [Some("standard"), Some(" default "), Some(""), Some(" \t ")] {
        assert_eq!(
            try_estimate_model_token_cost_usd_for_service_tier(model, tier, 1, 100, 25, 20),
            Some(standard),
        );
    }

    let fast = try_estimate_model_token_cost_usd_for_service_tier(
        model,
        Some("fast"),
        1,
        100,
        25,
        20,
    )
    .expect("fast estimate");
    let priority = try_estimate_model_token_cost_usd_for_service_tier(
        model,
        Some(" PRIORITY "),
        1,
        100,
        25,
        20,
    )
    .expect("priority alias estimate");
    assert_eq!(fast, priority);

    let doubled_group = try_estimate_model_token_cost_usd_for_service_tier(
        model,
        Some("fast"),
        1,
        200,
        50,
        40,
    )
    .expect("doubled group estimate");
    assert!((doubled_group - fast * 2.0).abs() < 1e-12);

    // Identical grouped token counts change cost when the largest
    // per-request prompt crosses the long-context boundary.
    let threshold = configured_model.long_context_threshold_tokens.unwrap();
    let short_request = try_estimate_model_token_cost_usd_for_service_tier(
        model,
        None,
        threshold,
        100,
        25,
        20,
    )
    .expect("boundary context estimate");
    let long_request = try_estimate_model_token_cost_usd_for_service_tier(
        model,
        None,
        threshold + 1,
        100,
        25,
        20,
    )
    .expect("long-context estimate");
    assert!(long_request > short_request);

    assert!(try_estimate_model_token_cost_usd_for_service_tier(
        "unknown-model-id",
        None,
        10,
        100,
        0,
        20,
    )
    .is_none());
    assert!(try_estimate_model_token_cost_usd_for_service_tier(
        model,
        Some("unrecognized-tier"),
        10,
        100,
        0,
        20,
    )
    .is_none());
}

#[test]
fn session_cost_requires_published_context_rates() {
    let threshold = CODEX_LOCAL_ACCESS_LONG_CONTEXT_THRESHOLD_TOKENS;
    let estimate = |model, tier, context| {
        try_estimate_model_token_cost_usd_for_service_tier(
            model, tier, context, 100, 25, 20,
        )
    };
    let standard_long = estimate("gpt-5.4", None, threshold + 1)
        .expect("published Standard long-context rate");
    assert_eq!(estimate("gpt-5.4", Some("fast"), threshold + 1), Some(standard_long));
    assert!(estimate("gpt-5.5", Some("priority"), threshold).is_some());
    assert!(estimate("gpt-5.5", Some("fast"), threshold + 1).is_none());
    assert!(estimate("gpt-5.5", None, threshold + 1).is_some());
    let unsupported_fast = HISTORICAL_CODEX_MODEL_PRICE_BOOK.iter()
        .find(|entry| entry.priority.is_none()).unwrap();
    assert!(estimate(unsupported_fast.model_id, Some("fast"), 1).is_none());

    let ultrafast = estimate("gpt-6-astra", Some("ultrafast"), threshold).unwrap();
    assert!(ultrafast > estimate("gpt-6-astra", Some("fast"), threshold).unwrap());
    assert!(estimate("gpt-6-astra", Some("ultrafast"), threshold + 1).unwrap() > ultrafast);
    assert!(estimate("gpt-5.5", Some("ultrafast"), 1).is_none());
}
