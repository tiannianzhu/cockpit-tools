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

fn pricing_test_collection() -> CodexLocalAccessCollection {
    let mut collection = serde_json::from_value(json!({
        "enabled": false,
        "port": 53823,
        "apiKey": "pricing-fixture",
        "accountIds": [],
        "createdAt": 1,
        "updatedAt": 1,
        "gatewayMode": "native",
        "nativeGatewayDefaultMigrated": true,
        "modelPricingVersion": DEFAULT_MODEL_PRICING_VERSION,
        "modelPricingDefaultsVersion": DEFAULT_MODEL_PRICING_VERSION,
    })).unwrap();
    sanitize_collection_structure(&mut collection).unwrap();
    collection
}

fn paid_control_pricing() -> CodexLocalAccessModelPricing {
    model_pricing("paid-fixture", None, codex_price(3.0, 0.25, 9.0), None, None, None)
}

fn legacy_standard_and_fast_pricing(model: &str) -> CodexLocalAccessModelPricing {
    model_pricing(
        model,
        Some(272_000),
        codex_price(5.0, 0.5, 30.0),
        None,
        Some(codex_price(10.0, 1.0, 60.0)),
        None,
    )
}

fn explicit_long_override() -> super::CodexLocalAccessModelPricing {
    let mut pricing = super::model_pricing(
        "gpt-5.5",
        Some(272_000),
        super::codex_price(5.0, 0.5, 30.0),
        Some(super::codex_price(7.0, 0.7, 40.0)),
        Some(super::codex_price(10.0, 1.0, 60.0)),
        None,
    );
    pricing.standard_long_price_override = true;
    pricing
}

fn long_override_usage(input_tokens: u64) -> super::UsageCapture {
    super::UsageCapture {
        input_tokens,
        ..super::UsageCapture::default()
    }
}

#[test]
fn ultrafast_uses_six_times_standard_and_preserves_long_context_boundaries() {
    for (model, short, long) in [
        ("gpt-6.1-sol", (12.0, 0.6, 60.0), (24.0, 1.2, 90.0)),
        ("gpt-6-astra", (60.0, 6.0, 300.0), (120.0, 12.0, 450.0)),
    ] {
        for (input, expected) in [(272_000, short), (272_001, long)] {
            let usage = long_override_usage(input);
            let price = super::resolve_effective_model_pricing(None, Some(model), Some(&usage), Some("ultrafast")).unwrap();
            assert!(super::prices_close(price.input_usd_per_million, expected.0));
            assert!(super::prices_close(price.cached_input_usd_per_million.unwrap(), expected.1));
            assert!(super::prices_close(price.output_usd_per_million, expected.2));
            let session_cost = super::try_estimate_model_token_cost_usd_for_service_tier(
                model, Some("ultrafast"), input, 100_000, 20_000, 10_000,
            ).expect("Ultrafast session pricing");
            let expected_cost = match (model, input > 272_000) {
                ("gpt-6.1-sol", false) => 1.572,
                ("gpt-6.1-sol", true) => 2.844,
                ("gpt-6-astra", false) => 7.92,
                ("gpt-6-astra", true) => 14.34,
                _ => unreachable!(),
            };
            assert!(super::prices_close(session_cost, expected_cost));
        }
    }
}

#[test]
fn speed_long_prices_are_independent_absolute_overrides() {
    use crate::models::codex_local_access::CodexLocalAccessPriceOverride;
    let mut pricing = explicit_long_override();
    pricing.fast_long_override = Some(CodexLocalAccessPriceOverride {
        input: Some(11.0), cached_input: Some(0.0), output: None,
    });
    pricing.ultrafast_long_override = Some(CodexLocalAccessPriceOverride {
        input: None, cached_input: None, output: Some(80.0),
    });
    let normalized = super::normalize_model_pricings(vec![pricing]);
    let stored: super::CodexLocalAccessModelPricing =
        serde_json::from_value(serde_json::to_value(&normalized[0]).unwrap()).unwrap();
    for (tokens, tier, expected) in [
        (272_000, "priority", (10.0, 1.0, 60.0)),
        (272_001, "priority", (11.0, 0.0, 90.0)),
        (272_001, "ultrafast", (42.0, 4.2, 80.0)),
        (272_001, "default", (7.0, 0.7, 40.0)),
    ] {
        let rates = compute_effective_unit_prices(&stored, &stored.model_id, Some(&long_override_usage(tokens)), Some(tier));
        assert!(super::prices_close(rates.input_usd_per_million, expected.0));
        assert!(super::prices_close(rates.cached_input_usd_per_million, expected.1));
        assert!(super::prices_close(rates.output_usd_per_million, expected.2));
    }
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
fn auto_review_session_cost_is_free_for_all_tiers_and_contexts() {
    for (tier, context) in [
        (None, 100),
        (
            Some("priority"),
            CODEX_LOCAL_ACCESS_LONG_CONTEXT_THRESHOLD_TOKENS + 1,
        ),
        (Some("ultrafast"), 100),
        (Some("unrecognized-tier"), 100),
    ] {
        assert_eq!(
            try_estimate_model_token_cost_usd_for_service_tier(
                "codex-auto-review",
                tier,
                context,
                1_000_000,
                250_000,
                100_000,
            ),
            Some(0.0),
            "tier: {tier:?}, context: {context}",
        );
    }
    assert_eq!(
        super::estimate_known_model_token_cost_usd(
            "codex-auto-review",
            1_000_000,
            250_000,
            100_000,
        ),
        Some(0.0),
    );
    assert!(
        super::estimate_known_model_token_cost_usd(
            "gpt-6.1-sol", 1_000_000, 250_000, 100_000,
        ).unwrap() > 0.0
    );
}

#[test]
fn auto_review_pricing_upgrade_removes_paid_preset() {
    let mut collection = pricing_test_collection();
    collection.model_pricing_version = 6;
    let custom = model_pricing(
        "gpt-5.6-luna",
        None,
        codex_price(9.9, 0.9, 19.0),
        None,
        None,
        None,
    );
    collection.model_pricings = vec![legacy_standard_and_fast_pricing("codex-auto-review"), custom];
    super::sanitize_collection_structure(&mut collection).unwrap();
    assert_eq!(collection.model_pricing_version, DEFAULT_MODEL_PRICING_VERSION);
    assert_eq!(collection.model_pricings.len(), 1);
    let kept = &collection.model_pricings[0];
    assert_eq!(kept.model_id, "gpt-5.6-luna");
    assert_eq!(kept.input_usd_per_million, 9.9);
    assert_eq!(kept.cached_input_usd_per_million, Some(0.9));
    assert_eq!(kept.output_usd_per_million, 19.0);
    let pricing = resolve_base_model_pricing(Some(&collection), "codex-auto-review").unwrap();
    assert_eq!(
        calculate_usage_cost_usd_from_tokens(1_000_000, 100_000, 250_000, &pricing),
        0.0,
    );
}

#[test]
fn auto_review_custom_prices_cannot_charge_gateway_requests() {
    let mut paid_review = model_pricing(
        "codex-auto-review", Some(272_000), codex_price(2.0, 0.5, 6.0),
        Some(codex_price(3.0, 0.7, 9.0)), Some(codex_price(7.0, 2.0, 17.0)), None,
    );
    paid_review.standard_long_price_override = true;
    let control = paid_control_pricing();
    let mut collection = pricing_test_collection();
    collection.model_pricings = vec![paid_review, control.clone()];
    let usage = UsageCapture {
        input_tokens: 1_000_000, output_tokens: 100_000, total_tokens: 1_100_000,
        cached_tokens: 250_000, reasoning_tokens: 0, token_breakdown: None,
    };
    for (model, tier, input) in [
        ("codex-auto-review", None, 100),
        ("codex-auto-review", None, usage.input_tokens),
        (" CODEX-AUTO-REVIEW ", Some("priority"), usage.input_tokens),
    ] {
        let request_usage = UsageCapture { input_tokens: input, ..usage.clone() };
        let pricing = resolve_effective_model_pricing(
            Some(&collection), Some(model), Some(&request_usage), tier,
        ).unwrap();
        assert_eq!(calculate_usage_cost_usd(Some(&request_usage), Some(&pricing)), 0.0,
            "model={model}, tier={tier:?}, input={input}");
        assert_eq!(pricing.input_usd_per_million, 0.0);
        assert_eq!(pricing.cached_input_usd_per_million, Some(0.0));
        assert_eq!(pricing.output_usd_per_million, 0.0);
    }
    assert_eq!(resolve_base_model_pricing(Some(&collection), "paid-fixture").unwrap(), control);
    assert!((calculate_usage_cost_usd(Some(&usage), Some(&control)) - 3.2125).abs() < 1e-9);
}

#[test]
fn ultrafast_defaults_upgrade_custom_versions_only_once() {
    for (old_version, migrated) in [
        (DEFAULT_MODEL_PRICING_VERSION - 1, true),
        (DEFAULT_MODEL_PRICING_VERSION + 32, true),
        (DEFAULT_MODEL_PRICING_VERSION + 32, false),
    ] {
        let mut collection = pricing_test_collection();
        let control = paid_control_pricing();
        collection.model_pricing_version = old_version;
        collection.model_pricings = vec![control.clone()];
        let mut legacy = serde_json::to_value(&collection).unwrap();
        let object = legacy.as_object_mut().unwrap();
        object.remove("modelPricingDefaultsVersion");
        object.insert("autoReviewPricingMigrated".into(), serde_json::json!(migrated));
        collection = serde_json::from_value(legacy).unwrap();

        super::sanitize_collection_structure(&mut collection).unwrap();
        assert_eq!(collection.model_pricing_version, old_version + 1);
        assert_eq!(collection.model_pricings, vec![control]);
        collection = serde_json::from_value(serde_json::to_value(&collection).unwrap()).unwrap();
        super::sanitize_collection_structure(&mut collection).unwrap();
        assert_eq!(collection.model_pricing_version, old_version + 1);
    }
}

#[test]
fn auto_review_custom_prices_upgrade_high_versions_only_once() {
    for had_override in [true, false] {
        let mut collection = pricing_test_collection();
        let old_version = DEFAULT_MODEL_PRICING_VERSION + 12;
        collection.model_pricing_version = old_version;
        let control = paid_control_pricing();
        collection.model_pricings = vec![control.clone()];
        if had_override {
            collection.model_pricings.push(model_pricing(
                "codex-auto-review", None, codex_price(2.0, 0.5, 6.0), None, None, None,
            ));
        } else {
            // Old configuration cannot reveal its pricing policy from the user version.
            let mut old_json = serde_json::to_value(&collection).unwrap();
            old_json.as_object_mut().unwrap().remove("modelPricingDefaultsVersion");
            collection = serde_json::from_value(old_json).unwrap();
            assert_eq!(collection.model_pricing_defaults_version, 0);
        }
        super::sanitize_collection_structure(&mut collection).unwrap();
        assert_eq!(collection.model_pricing_version, old_version + 1, "had_override={had_override}");
        assert_eq!(collection.model_pricing_defaults_version, DEFAULT_MODEL_PRICING_VERSION);
        assert_eq!(collection.model_pricings, vec![control]);
        collection = serde_json::from_value(serde_json::to_value(&collection).unwrap()).unwrap();
        super::sanitize_collection_structure(&mut collection).unwrap();
        assert_eq!(collection.model_pricing_version, old_version + 1);
    }
}

#[test]
fn auto_review_custom_prices_reprice_history_without_changing_usage() {
    let old_version = DEFAULT_MODEL_PRICING_VERSION + 12;
    let dir = tempfile::tempdir().unwrap();
    let mut conn = open_local_access_logs_db_once(&dir.path().join("logs.sqlite"), true).unwrap();
    let usage = UsageCapture {
        input_tokens: 1_000_000, output_tokens: 100_000, total_tokens: 1_100_000,
        cached_tokens: 250_000, reasoning_tokens: 0, token_breakdown: None,
    };
    let control = paid_control_pricing();
    let legacy_review = model_pricing(
        "codex-auto-review", None, codex_price(10.0, 1.0, 45.0), None, None, None,
    );
    for (request, pricing, cost) in [
        ("review", &legacy_review, 12.25),
        ("control", &control, 3.2125),
    ] {
        let event = CodexLocalAccessUsageEvent {
            timestamp: 1_700_000_000_000,
            request_id: request.into(),
            account_id: "fixture-account".into(),
            model_id: pricing.model_id.clone(),
            request_kind: CodexLocalAccessRequestKind::Text,
            success: true,
            input_tokens: usage.input_tokens,
            output_tokens: usage.output_tokens,
            total_tokens: usage.total_tokens,
            cached_tokens: usage.cached_tokens,
            input_usd_per_million: pricing.input_usd_per_million,
            output_usd_per_million: pricing.output_usd_per_million,
            cached_input_usd_per_million: pricing.cached_input_usd_per_million,
            estimated_cost_usd: cost,
            model_pricing_version: old_version,
            ..Default::default()
        };
        insert_local_access_usage_event_with_identity(&conn, &event, None).unwrap();
    }
    let before: (i64, i64, i64, i64, i64) = conn.query_row(
        "SELECT COUNT(*), SUM(input_tokens), SUM(output_tokens), SUM(total_tokens), SUM(cached_tokens) FROM request_logs",
        [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
    ).unwrap();
    let mut collection = pricing_test_collection();
    collection.model_pricing_version = old_version;
    collection.model_pricings = vec![control.clone()];
    let mut old_json = serde_json::to_value(&collection).unwrap();
    old_json.as_object_mut().unwrap().remove("modelPricingDefaultsVersion");
    collection = serde_json::from_value(old_json).unwrap();
    assert_eq!(collection.model_pricing_defaults_version, 0);
    super::sanitize_collection_structure(&mut collection).unwrap();
    assert!(collection.model_pricing_version > old_version);
    let review_models = vec!["codex-auto-review".to_string()];
    assert_eq!(count_request_logs_for_model_ids(
        &conn, Some(&review_models), Some(collection.model_pricing_version),
    ).unwrap(), 1);
    reprice_request_logs_for_collection(&mut conn, &collection).unwrap();
    let review: (f64, u64, f64, f64, Option<f64>) = conn.query_row(
        "SELECT estimated_cost_usd, model_pricing_version, input_usd_per_million, output_usd_per_million, cached_input_usd_per_million FROM request_logs WHERE request_id='review'",
        [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
    ).unwrap();
    assert_eq!(review.0, 0.0);
    assert!(review.1 > old_version);
    assert_eq!((review.2, review.3, review.4), (0.0, 0.0, Some(0.0)));
    let control_cost: f64 = conn.query_row(
        "SELECT estimated_cost_usd FROM request_logs WHERE request_id='control'", [], |row| row.get(0),
    ).unwrap();
    assert!((control_cost - 3.2125).abs() < 1e-9);
    assert_eq!(resolve_base_model_pricing(Some(&collection), "paid-fixture").unwrap(), control);
    let after = conn.query_row(
        "SELECT COUNT(*), SUM(input_tokens), SUM(output_tokens), SUM(total_tokens), SUM(cached_tokens) FROM request_logs",
        [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
    ).unwrap();
    assert_eq!(before, after);
    drop(conn);
}

#[test]
fn terra_defaults_upgrade_reprices_deployed_version_10_once() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = open_local_access_logs_db_once(&dir.path().join("logs.sqlite"), true).unwrap();
    let usage = UsageCapture {
        input_tokens: 200_000, output_tokens: 10_000, total_tokens: 210_000,
        cached_tokens: 100_000, reasoning_tokens: 0, token_breakdown: None,
    };
    // Reproduce a persisted request from before Terra had built-in prices.
    let event = CodexLocalAccessUsageEvent {
        timestamp: 1_700_000_000_000,
        request_id: "terra".into(),
        account_id: "fixture-account".into(),
        model_id: "gpt-6.1-terra".into(),
        request_kind: CodexLocalAccessRequestKind::Text,
        success: true,
        input_tokens: usage.input_tokens,
        output_tokens: usage.output_tokens,
        total_tokens: usage.total_tokens,
        cached_tokens: usage.cached_tokens,
        model_pricing_version: 10,
        ..Default::default()
    };
    insert_local_access_usage_event_with_identity(&conn, &event, None).unwrap();
    let before: (i64, i64, i64, i64) = conn.query_row(
        "SELECT input_tokens, output_tokens, total_tokens, cached_tokens FROM request_logs WHERE request_id='terra'",
        [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    ).unwrap();
    let control = paid_control_pricing();
    let mut collection = pricing_test_collection();
    collection.model_pricing_version = 10;
    collection.model_pricing_defaults_version = 10;
    collection.model_pricings = vec![control.clone()];
    super::sanitize_collection_structure(&mut collection).unwrap();
    assert!(collection.model_pricing_version > 10);
    assert!(collection.model_pricing_defaults_version > 10);
    assert_eq!(collection.model_pricings, vec![control.clone()]);
    let migrated_version = collection.model_pricing_version;
    let migrated_defaults_version = collection.model_pricing_defaults_version;
    let terra_models = vec!["gpt-6.1-terra".to_string()];
    assert_eq!(count_request_logs_for_model_ids(
        &conn, Some(&terra_models), Some(migrated_version),
    ).unwrap(), 1, "the migrated version must select the old row for background repricing");
    reprice_request_logs_for_collection(&mut conn, &collection).unwrap();
    let repriced: (f64, u64, f64, f64, Option<f64>) = conn.query_row(
        "SELECT estimated_cost_usd, model_pricing_version, input_usd_per_million, output_usd_per_million, cached_input_usd_per_million FROM request_logs WHERE request_id='terra'",
        [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
    ).unwrap();
    // Published Standard rates: 100k uncached * $1/M + 100k cached * $0.05/M + 10k output * $5/M.
    assert!((repriced.0 - 0.155).abs() < 1e-9);
    assert_eq!(repriced.1, migrated_version);
    assert_eq!((repriced.2, repriced.3, repriced.4), (1.0, 5.0, Some(0.05)));
    let after = conn.query_row(
        "SELECT input_tokens, output_tokens, total_tokens, cached_tokens FROM request_logs WHERE request_id='terra'",
        [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    ).unwrap();
    assert_eq!(before, after);
    collection = serde_json::from_value(serde_json::to_value(&collection).unwrap()).unwrap();
    super::sanitize_collection_structure(&mut collection).unwrap();
    assert_eq!(collection.model_pricing_version, migrated_version);
    assert_eq!(collection.model_pricing_defaults_version, migrated_defaults_version);
    assert_eq!(collection.model_pricings, vec![control]);
    assert_eq!(count_request_logs_for_model_ids(
        &conn, Some(&terra_models), Some(collection.model_pricing_version),
    ).unwrap(), 0);
    drop(conn);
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
    assert!(super::prices_close(
        estimate("gpt-5.5", Some("ultrafast"), 1).unwrap(),
        estimate("gpt-5.5", None, 1).unwrap() * 6.0,
    ));
}

#[test]
fn stale_defaults_are_removed_once_even_after_user_price_edits() {
    // v12 could mark the defaults migrated without removing old snapshots.
    for defaults_version in [11, 12] {
        let mut collection = pricing_test_collection();
        let user_version = DEFAULT_MODEL_PRICING_VERSION + 5;
        collection.model_pricing_version = user_version;
        collection.model_pricing_defaults_version = defaults_version;
        let old = legacy_standard_and_fast_pricing("gpt-5.5");
        let mut custom = legacy_standard_and_fast_pricing("gpt-5.6-sol");
        custom.long_context_threshold_tokens = Some(150_000);
        collection.model_pricings = vec![old, custom];

        assert!(sanitize_collection_structure(&mut collection).unwrap());
        assert_eq!(collection.model_pricings.len(), 1);
        assert_eq!(collection.model_pricings[0].model_id, "gpt-5.6-sol");
        assert_eq!(
            collection.model_pricings[0].long_context_threshold_tokens,
            Some(150_000)
        );
        let price = resolve_base_model_pricing(Some(&collection), "gpt-5.5").unwrap();
        assert_eq!(price.priority_input_usd_per_million, Some(12.5));
        assert_eq!(collection.model_pricing_defaults_version, DEFAULT_MODEL_PRICING_VERSION);
        assert_eq!(collection.model_pricing_version, user_version + 1);

        let saved = serde_json::to_value(&collection).unwrap();
        let mut reloaded = serde_json::from_value(saved).unwrap();
        assert!(!sanitize_collection_structure(&mut reloaded).unwrap());
        assert_eq!(reloaded.model_pricing_version, user_version + 1);
    }
}

#[test]
fn drops_legacy_default_56_overrides_but_keeps_custom_rates() {
    let kept = super::drop_superseded_default_56_model_pricings(vec![
        legacy_standard_and_fast_pricing("gpt-5.6-sol"),
        legacy_standard_and_fast_pricing("gpt-5.6"),
        model_pricing(
            "gpt-5.6-terra",
            Some(272_000),
            codex_price(2.5, 0.25, 15.0),
            None,
            Some(codex_price(5.0, 0.5, 30.0)),
            None,
        ),
        model_pricing(
            "gpt-5.6-luna",
            Some(272_000),
            codex_price(1.0, 0.1, 6.0),
            None,
            Some(codex_price(2.0, 0.2, 12.0)),
            None,
        ),
        model_pricing(
            "gpt-5.6-luna",
            Some(272_000),
            codex_price(9.9, 0.9, 19.0),
            None,
            None,
            None,
        ),
        legacy_standard_and_fast_pricing("gpt-5.5"),
    ]);
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].model_id, "gpt-5.6-luna");
    assert_eq!(kept[0].input_usd_per_million, 9.9);

    let mut upgraded = pricing_test_collection();
    upgraded.model_pricing_version = 3;
    upgraded.model_pricings = vec![
        legacy_standard_and_fast_pricing("gpt-5.6-sol"),
        model_pricing(
            "gpt-5.6-luna",
            Some(272_000),
            codex_price(9.9, 0.9, 19.0),
            None,
            None,
            None,
        ),
    ];
    super::sanitize_collection_structure(&mut upgraded).expect("upgrade pricing book");
    assert_eq!(upgraded.model_pricing_version, DEFAULT_MODEL_PRICING_VERSION);
    assert_eq!(upgraded.model_pricings.len(), 1);
    assert_eq!(upgraded.model_pricings[0].model_id, "gpt-5.6-luna");
    assert_eq!(upgraded.model_pricings[0].input_usd_per_million, 9.9);

    let mut custom_after_upgrade = pricing_test_collection();
    custom_after_upgrade.model_pricings = vec![legacy_standard_and_fast_pricing("gpt-5.6-sol")];
    super::sanitize_collection_structure(&mut custom_after_upgrade)
        .expect("keep prices customized after upgrade");
    assert_eq!(custom_after_upgrade.model_pricings.len(), 1);

    let mut collection = pricing_test_collection();
    collection.model_pricings = vec![model_pricing(
        "gpt-5.6-luna",
        Some(272_000),
        codex_price(1.0, 0.1, 6.0),
        None,
        Some(codex_price(2.0, 0.2, 12.0)),
        None,
    )];
    let usage = UsageCapture {
        input_tokens: 100,
        output_tokens: 10,
        total_tokens: 110,
        cached_tokens: 0,
        reasoning_tokens: 0,
        token_breakdown: None,
    };
    collection.model_pricings =
        super::drop_superseded_default_56_model_pricings(collection.model_pricings);
    let luna = resolve_effective_model_pricing(
        Some(&collection),
        Some("gpt-5.6-luna"),
        Some(&usage),
        None,
    )
    .expect("legacy snapshot should fall back to new book");
    assert_eq!(luna.input_usd_per_million, 0.2);
    assert_eq!(luna.output_usd_per_million, 1.2);
}

#[test]
fn retired_gpt_55_session_cost_preserves_fast_rates() {
    assert_eq!(try_estimate_model_token_cost_usd_for_service_tier(
        "gpt-5.5", Some("priority"), 272_000, 1_000_000, 0, 0,
    ), Some(12.5));
}

#[test]
fn grok_47_prices_match_official_inclusive_long_context_and_exact_aliases() {
    for model in ["grok-4.7", "grok-4.7-latest", "xai/grok-4.7", "team/GROK-4.7(high)"] {
        for (input_tokens, rates) in [(199_999, (2.0, 0.5, 6.0)), (200_000, (4.0, 1.0, 12.0)), (200_001, (4.0, 1.0, 12.0))] {
            let usage = UsageCapture { input_tokens, cached_tokens: 100_000, output_tokens: 10_000, ..Default::default() };
            for tier in [None, Some("priority"), Some("flex"), Some("ultrafast")] {
                let pricing = resolve_effective_model_pricing(None, Some(model), Some(&usage), tier).unwrap();
                assert_eq!((pricing.input_usd_per_million, pricing.cached_input_usd_per_million.unwrap(), pricing.output_usd_per_million), rates, "{model}/{input_tokens}/{tier:?}");
                let expected = (input_tokens - 100_000) as f64 * rates.0 / 1_000_000.0 + 100_000.0 * rates.1 / 1_000_000.0 + 10_000.0 * rates.2 / 1_000_000.0;
                assert!((calculate_usage_cost_usd(Some(&usage), Some(&pricing)) - expected).abs() < 1e-10);
                let session_cost = try_estimate_model_token_cost_usd_for_service_tier(
                    model, tier, input_tokens, input_tokens, 100_000, 10_000,
                ).expect("published Grok session rates");
                assert!((session_cost - expected).abs() < 1e-10);
            }
        }
    }
    for unknown in ["grok-4.7-build-fast", "grok-4.7-preview", "grok-4.70", "grok-5", "custom-grok-4.7"] {
        assert!(super::price_book_entry_for_model(unknown).is_none(), "{unknown}");
    }
}

#[test]
fn grok_47_session_report_and_request_costs_agree_across_context_boundary() {
    use crate::modules::codex_session_usage::apply_report_cost;
    use cockpit_session_usage::{CodexSessionUsageQuery, SessionUsageStore, UsageInstance};

    let dir = tempfile::tempdir().unwrap();
    let sessions = dir.path().join("sessions");
    std::fs::create_dir(&sessions).unwrap();
    let session_id = "00000000-0000-4000-8000-000000000001";
    let minute_start = 1_783_652_400;
    let usage_record = |response_id: &str, timestamp: &str, input_tokens: u64| {
        json!({
            "type": "token_usage_record", "timestamp": timestamp,
            "payload": {
                "thread_id": session_id, "response_id": response_id,
                "usage": {"input_tokens": input_tokens, "cached_input_tokens": 100_000, "output_tokens": 10_000}
            }
        })
    };
    let records = [
        json!({
            "type": "session_meta", "timestamp": "2026-07-10T03:00:00Z",
            "payload": {"id": session_id, "cwd": "/fixture/project"}
        }),
        json!({"type": "event_msg", "payload": {
            "type": "thread_settings_applied", "thread_id": session_id,
            "thread_settings": {"model": "grok-4.7", "service_tier": "default"}
        }}),
        usage_record("resp-short", "2026-07-10T03:00:01Z", 199_999),
        usage_record("resp-long", "2026-07-10T03:00:02Z", 200_000),
    ];
    let rollout = records
        .iter()
        .map(serde_json::Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(
        sessions.join(format!("rollout-2026-07-10T03-00-00-{session_id}.jsonl")),
        format!("{rollout}\n"),
    )
    .unwrap();
    let instances = [UsageInstance {
        id: "fixture".into(),
        name: "Pricing fixture".into(),
        data_dir: dir.path().to_path_buf(),
    }];
    let store = SessionUsageStore::open_path(dir.path().join("usage.sqlite"));
    assert_eq!(store.sync(true, &instances).unwrap().imported, 2);
    let query = CodexSessionUsageQuery {
        from_timestamp: Some(minute_start),
        to_timestamp: Some(minute_start + 59),
        include_projects: true,
        ..Default::default()
    };

    // Uncached input / cached input / output is $2 / $0.50 / $6 per million
    // below 200k input tokens and $4 / $1 / $12 at and above 200k.
    let short_cost = 0.309998;
    let long_cost = 0.62;
    let expected_total = short_cost + long_cost;
    let mut report = store.query(&query, &instances).unwrap();
    apply_report_cost(&mut report);
    assert_eq!(report.totals.request_count, 2);
    assert!(prices_close(
        report.totals.estimated_cost_usd,
        expected_total
    ));
    let [session] = report.session_tokens.as_deref().unwrap() else {
        panic!("expected one session");
    };
    assert_eq!(session.session_id, session_id);
    assert!(prices_close(
        session.estimated_cost_usd.unwrap(),
        expected_total
    ));
    for rows in [
        &report.by_model,
        &report.by_plan,
        &report.by_instance,
        &report.by_project,
        &report.by_day,
        &report.by_hour,
    ] {
        assert_eq!(rows.len(), 1);
        assert!(prices_close(
            rows[0].estimated_cost_usd.unwrap(),
            expected_total
        ));
    }

    let mut page = store.query_requests(&query, None, &instances).unwrap();
    page.apply_cost(|model, usage| {
        try_estimate_model_token_cost_usd_for_service_tier(
            model,
            usage.service_tier.as_deref(),
            usage.context_input_tokens,
            usage.input_tokens,
            usage.cached_input_tokens,
            usage.output_tokens,
        )
    });
    assert_eq!(page.rows.len(), 2);
    for (request, (input_tokens, cost)) in
        page.rows.iter().zip([(200_000, long_cost), (199_999, short_cost)])
    {
        let request = serde_json::to_value(request).unwrap();
        assert_eq!(request["inputTokens"].as_u64(), Some(input_tokens));
        assert!(prices_close(
            request["estimatedCostUsd"].as_f64().unwrap(),
            cost
        ));
    }
}

#[test]
fn retired_prices_are_history_only_and_upgrade_preserves_custom_rates() {
    use super::{
        default_model_pricing_presets, price_book_entry_to_model_pricing,
        HISTORICAL_CODEX_MODEL_PRICE_BOOK,
    };
    assert!(default_model_pricing_presets()
        .iter()
        .all(|price| {
            price.model_id != "gpt-5.5"
                && !crate::modules::codex_wakeup::is_codex_model_before_5_5(&price.model_id)
        }));
    let legacy = price_book_entry_to_model_pricing(
        HISTORICAL_CODEX_MODEL_PRICE_BOOK
            .iter()
            .find(|entry| entry.model_id == "gpt-5.5")
            .unwrap(),
    );
    let mut collection = pricing_test_collection();
    collection.model_pricing_version = 8;
    collection.model_pricing_defaults_version = DEFAULT_MODEL_PRICING_VERSION;
    let mut customized = legacy.clone();
    customized.model_id = "gpt-5.4-mini".into();
    customized.input_usd_per_million = 99.0;
    collection.model_pricings = vec![legacy, customized.clone()];
    super::sanitize_collection_structure(&mut collection).unwrap();
    assert_eq!(
        collection.model_pricing_version,
        DEFAULT_MODEL_PRICING_VERSION
    );
    assert!(collection.model_pricing_version > 8);
    assert_eq!(collection.model_pricings.len(), 1);
    assert_eq!(collection.model_pricings[0].input_usd_per_million, 99.0);
    assert_eq!(collection.model_pricings[0].model_id, customized.model_id);
    assert!(!super::sanitize_collection_structure(&mut collection).unwrap());
}

#[test]
fn gpt_6_2_official_rates_use_request_date_and_cache_lifetimes() {
    use super::{calculate_usage_cost_usd, native_usage_capture, resolve_effective_model_pricing_at};
    let change = 1_803_888_000_000;
    for (model, standard) in [("team/gpt-6.2-sol-2026-11-17", [2., 0.1, 10.]), ("gpt-6.2-astra", [8., 0.4, 40.])] {
        let usage = native_usage_capture(&serde_json::json!({
            "input_tokens": 12_000,
            "output_tokens": 100,
            "input_tokens_details": {
                "cached_tokens": 4000, "cache_write_tokens": 7000,
                "cache_write_tokens_details": {"ttl_30m_tokens": 3000, "ttl_12h_tokens": 4000}
            }
        }));
        for (timestamp, factor) in [(change - 1, 3.0), (change, 6.0)] {
            let price = resolve_effective_model_pricing_at(None, Some(model), Some(&usage), Some("ultrafast"), timestamp).unwrap();
            assert_eq!(price.input_usd_per_million, standard[0] * factor);
            assert_eq!(price.cached_input_usd_per_million, Some(standard[1] * factor));
            assert_eq!(price.output_usd_per_million, standard[2] * factor);
            let expected = (standard[0] * (1000. + 3000. * 1.25 + 4000. * 2.5)
                + standard[1] * 4000. + standard[2] * 100.) * factor / 1_000_000.;
            assert!((calculate_usage_cost_usd(Some(&usage), Some(&price)) - expected).abs() < 1e-12);
        }
        let long = native_usage_capture(&serde_json::json!({"input_tokens":272001,"output_tokens":1}));
        let price = resolve_effective_model_pricing_at(None, Some(model), Some(&long), Some("priority"), change).unwrap();
        assert_eq!(price.input_usd_per_million, standard[0] * 4.);
        assert_eq!(price.output_usd_per_million, standard[2] * 3.);
    }
}


#[test]
fn request_log_db_preserves_api_key_label_error_and_pricing_version() {
    let dir = tempfile::tempdir().unwrap();
    let conn = open_local_access_logs_db_once(&dir.path().join("logs.sqlite"), true).unwrap();
    let pricing_version = DEFAULT_MODEL_PRICING_VERSION + 1;
    let long_error = format!("upstream failed: {} tail-marker", "provider diagnostic ".repeat(128));
    let event = CodexLocalAccessUsageEvent {
        request_id: "req-long-error".into(),
        timestamp: 1_700_000_000_000,
        api_key_id: "key-1".into(),
        api_key_label: "Production Key".into(),
        model_id: "gpt-5.4".into(),
        request_kind: CodexLocalAccessRequestKind::Text,
        error_message: long_error.clone(),
        model_pricing_version: pricing_version,
        ..Default::default()
    };
    insert_local_access_usage_event_with_identity(&conn, &event, None).unwrap();
    let loaded: (String, String, u64) = conn.query_row(
        "SELECT api_key_label, error_message, model_pricing_version FROM request_logs WHERE request_id='req-long-error'",
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    ).unwrap();
    assert_eq!(loaded, ("Production Key".into(), long_error, pricing_version));
}

#[test]
fn background_reprice_reads_only_stale_pricing_versions() {
    let dir = tempfile::tempdir().unwrap();
    let conn = open_local_access_logs_db_once(&dir.path().join("logs.sqlite"), true).unwrap();
    let stale_version = DEFAULT_MODEL_PRICING_VERSION;
    let current_version = stale_version + 1;
    for (request_id, timestamp, model_pricing_version) in [
        ("req-stale", 1_700_000_000_000, stale_version),
        ("req-current", 1_700_000_000_001, current_version),
    ] {
        let event = CodexLocalAccessUsageEvent {
            request_id: request_id.into(),
            timestamp,
            model_id: "gpt-5.4".into(),
            request_kind: CodexLocalAccessRequestKind::Text,
            success: true,
            input_tokens: 1_000,
            total_tokens: 1_000,
            model_pricing_version,
            ..Default::default()
        };
        insert_local_access_usage_event_with_identity(&conn, &event, None).unwrap();
    }

    let model_ids = vec!["gpt-5.4".to_string()];
    assert_eq!(
        count_request_logs_for_model_ids(&conn, Some(&model_ids), Some(current_version)).unwrap(),
        1,
    );
    let mut cursors = HashMap::from([("gpt-5.4".to_string(), 0_i64)]);
    let rows = read_request_log_reprice_batch(&conn, &mut cursors, 10, Some(current_version)).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].previous_model_pricing_version, stale_version);
}
