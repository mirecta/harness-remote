-- Second factor (TOTP) for sensitive features (remote desktop): until when this browser session is verified.
ALTER TABLE web_sessions ADD COLUMN mfa_until TEXT;
