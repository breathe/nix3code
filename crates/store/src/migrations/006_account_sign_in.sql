-- Whether the provider says a login is signed in (NULL until asked), and as whom.
ALTER TABLE accounts ADD COLUMN signed_in INTEGER;
ALTER TABLE accounts ADD COLUMN email TEXT;
