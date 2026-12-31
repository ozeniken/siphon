-- Finding messages by what they say and by who wrote them.

-- The words of `message.text`, which it does not keep a second time.
CREATE VIRTUAL TABLE message_text USING fts5 (
  text, content = 'message', content_rowid = 'id', columnsize = 0,
  -- Emoji (So) are words too.
  tokenize = "unicode61 categories 'L* N* Co So'"
);
INSERT INTO message_text (message_text) VALUES ('rebuild');
CREATE TRIGGER message_said AFTER INSERT ON message BEGIN
  INSERT INTO message_text (rowid, text) VALUES (new.id, new.text);
END;
CREATE TRIGGER message_reworded AFTER UPDATE OF text ON message
WHEN old.text <> new.text BEGIN
  INSERT INTO message_text (message_text, rowid, text) VALUES ('delete', old.id, old.text);
  INSERT INTO message_text (rowid, text) VALUES (new.id, new.text);
END;
CREATE TRIGGER message_gone AFTER DELETE ON message BEGIN
  INSERT INTO message_text (message_text, rowid, text) VALUES ('delete', old.id, old.text);
END;

CREATE INDEX message_by ON message (look);
