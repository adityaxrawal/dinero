-- U-22: the Gmail email a statement came from (sender, subject, date, bank),
-- kept on the queued row so a statement parked for card confirmation still
-- shows where it came from, also after a restart re-queues it.
ALTER TABLE statements ADD COLUMN source_meta_json TEXT;
