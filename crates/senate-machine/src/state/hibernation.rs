//! Sleep extends the existing pause row. NULL phase is a normal pause.
//! A claim is an atomic conditional write, including across Store connections.
use super::*;
use crate::ipc::Hibernation;

impl Store {
    /// Convert a dormant seat to an explicit stop, atomically excluding
    /// message-triggered launches and preserving its restore record.
    pub(crate) fn stop_sleeping(
        &self,
        agent: &SenatorName,
        host: &EventId,
    ) -> Result<bool, StoreError> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let stopped = tx.execute(
            "DELETE FROM hosted_paused WHERE agent=?1 AND sleep_host=?2
             AND phase IN ('hibernated','failed')",
            params![agent_text(agent), host.to_string()],
        )? == 1;
        if stopped {
            tx.execute(
                "INSERT OR REPLACE INTO hosted_stopped(agent, stopped_at) VALUES (?1,?2)",
                params![agent_text(agent), Utc::now().timestamp_millis()],
            )?;
        }
        tx.commit()?;
        Ok(stopped)
    }

    pub(crate) fn sleeping_host(&self, id: &EventId) -> Result<bool, StoreError> {
        Ok(self
            .conn()
            .prepare("SELECT 1 FROM hosted_paused WHERE sleep_host=?1")?
            .exists([id.to_string()])?)
    }

    pub(crate) fn sleeping_phase(
        &self,
        session_id: &str,
    ) -> Result<Option<Hibernation>, StoreError> {
        let phase: Option<String> = self
            .conn()
            .query_row(
                "SELECT phase FROM hosted_paused WHERE sleep_session=?1 AND phase IS NOT NULL",
                [session_id],
                |row| row.get(0),
            )
            .optional()?;
        phase
            .map(|v| {
                Hibernation::parse(&v)
                    .ok_or_else(|| StoreError::Corrupt(format!("invalid sleep phase {v}")))
            })
            .transpose()
    }

    pub(crate) fn begin_hibernation(
        &self,
        s: &Session,
        host: &EventId,
    ) -> Result<bool, StoreError> {
        let Some(c) = s.committee() else {
            return Ok(false);
        };
        Ok(self.conn().execute(
            "INSERT OR IGNORE INTO hosted_paused
             (agent, committee, paused_at, sleep_session, sleep_host, phase)
             SELECT agent, ?2, ?3, session_id, host_id, 'hibernating' FROM sessions
             WHERE agent=?1 AND session_id=?4 AND host_id=?5 AND incarnation=?6 AND state='live'
               AND COALESCE(joined_committee,inferred_committee)=?2
               AND NOT EXISTS (SELECT 1 FROM hosted_stopped WHERE agent=?1)
               AND NOT EXISTS (SELECT 1 FROM queue WHERE agent=?1 AND
                 (status IN ('pending','queued','inflight') OR recovering<>0))",
            params![
                agent_text(&s.agent),
                c.as_str(),
                Utc::now().timestamp_millis(),
                s.session_id,
                host.to_string(),
                s.incarnation.cast_signed()
            ],
        )? == 1)
    }

    pub(crate) fn transition_sleep(
        &self,
        p: &Paused,
        next: Option<Hibernation>,
    ) -> Result<bool, StoreError> {
        let (Some(from), Some(sid), Some(host)) = (p.phase, &p.sleep_session, &p.sleep_host) else {
            return Ok(false);
        };
        let key = params![
            agent_text(&p.agent),
            sid,
            host.to_string(),
            from.as_str(),
            p.paused_at.timestamp_millis()
        ];
        let conn = self.conn();
        let changed = match next {
            None => conn.execute(
                "DELETE FROM hosted_paused WHERE agent=?1 AND sleep_session=?2
                AND sleep_host=?3 AND phase=?4 AND paused_at=?5",
                key,
            )?,
            Some(to) => {
                if !matches!(
                    (from, to),
                    (
                        Hibernation::Hibernating,
                        Hibernation::Hibernated | Hibernation::Failed
                    ) | (
                        Hibernation::Hibernated | Hibernation::Failed,
                        Hibernation::Waking
                    ) | (
                        Hibernation::Waking,
                        Hibernation::Hibernated | Hibernation::Failed
                    )
                ) {
                    return Ok(false);
                }
                conn.execute(
                    "UPDATE hosted_paused SET phase=?6,
                    sleep_host=CASE WHEN ?4='waking' THEN COALESCE(
                      (SELECT host_id FROM sessions WHERE agent=?1 AND session_id=?2),sleep_host)
                      ELSE sleep_host END WHERE agent=?1 AND sleep_session=?2
                    AND sleep_host=?3 AND phase=?4 AND paused_at=?5
                    AND NOT EXISTS (SELECT 1 FROM hosted_stopped WHERE agent=?1)
                    AND (?6 <> 'waking' OR EXISTS (SELECT 1 FROM sessions WHERE session_id=?2
                        AND agent=?1 AND host_id=?3 AND state<>'live'))",
                    params![
                        agent_text(&p.agent),
                        sid,
                        host.to_string(),
                        from.as_str(),
                        p.paused_at.timestamp_millis(),
                        to.as_str()
                    ],
                )?
            }
        };
        Ok(changed == 1)
    }
}
