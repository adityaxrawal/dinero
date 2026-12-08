-- U-12 (plan F5.6, owner decision D6): the generic pattern's agreement record
-- per bank. Each trusted result (a booked AI answer, a user confirmation or
-- correction) the generic pattern also read counts as an agreement or a
-- disagreement; its confidence for that bank is the Wilson lower bound.
CREATE TABLE IF NOT EXISTS generic_pattern_record (
    bank_name TEXT PRIMARY KEY,
    agreements INTEGER NOT NULL DEFAULT 0,
    disagreements INTEGER NOT NULL DEFAULT 0,
    updated_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP
);
