gpui: Anchor the `FontFeatures` JSON schema pattern to four ASCII letters or
digits, and make `FontFeatures::is_calt_enabled` use the last `calt` entry and
treat any nonzero value as enabled.
