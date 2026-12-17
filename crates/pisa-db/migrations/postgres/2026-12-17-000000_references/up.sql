-- References: what search finds that pisa hasn't compiled, as whoever keeps
-- them pushed them, each with the search service's record of it: its text
-- and its vector.
CREATE TABLE search_references (
    library TEXT NOT NULL,
    id TEXT NOT NULL,
    rev TEXT NOT NULL,
    record JSONB NOT NULL,
    PRIMARY KEY (library, id)
);
