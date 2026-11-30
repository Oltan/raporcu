-- 0.2.8: test işi yarıda kalıp pipeline'ın fix işi koşmadıysa divan fix pipeline'ını kendisi başlatır;
-- aynı koşum için bir kez.
ALTER TABLE runs ADD COLUMN otomatik_fix_at TEXT;
