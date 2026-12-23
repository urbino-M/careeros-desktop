-- Seed fixed task efforts only. Account-specific capabilities come from model/list.
INSERT OR IGNORE INTO provider_models
    (id, provider_id, model_slug, display_name, supports_reasoning, supports_tools, supports_vision, metadata_json)
VALUES
    ('openai:gpt-6.3-astra', 'openai', 'gpt-6.3-astra', 'GPT-6.3 Astra', 1, 1, 1,
     '{"reasoningLevels":["low","medium","high","xhigh","max","ultra"]}');

-- Upgrade only relays that previously discovered this exact model.
UPDATE provider_models
SET supports_vision = 1,
    metadata_json = json_set(metadata_json, '$.reasoningLevels', json('["low","medium","high","xhigh","max"]'))
WHERE model_slug = 'gpt-6.3-astra'
  AND provider_id IN (SELECT id FROM model_providers WHERE adapter_kind = 'responses_relay');
