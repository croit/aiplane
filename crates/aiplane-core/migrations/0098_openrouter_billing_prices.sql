-- Keep the observed unit independent of the unit used for purchase ceilings.
ALTER TABLE openrouter_model_policies ADD COLUMN observed_price_unit TEXT
    CHECK (observed_price_unit IN ('tokens', 'seconds'));
ALTER TABLE openrouter_model_policies ADD COLUMN cheapest_cache_read_price REAL;
