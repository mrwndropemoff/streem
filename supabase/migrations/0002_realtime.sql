-- Streem watch parties: who may use an account's Realtime channel.
--
-- Every signed-in device joins one private channel, `account:<account id>`, and announces
-- itself there with Presence. These policies on realtime.messages let an authenticated user
-- read and write that one topic and no other. The anonymous role gets nothing.
--
-- Realtime Authorization: realtime.topic() is the channel's name without the client's
-- "realtime:" prefix. Presence needs both policies: reading to hear the others, writing to
-- announce itself.
--
-- Safe to run more than once.

drop policy if exists streem_account_channel_read on realtime.messages;
create policy streem_account_channel_read on realtime.messages
  for select to authenticated
  using ((select realtime.topic()) = 'account:' || (select auth.uid())::text);

drop policy if exists streem_account_channel_write on realtime.messages;
create policy streem_account_channel_write on realtime.messages
  for insert to authenticated
  with check ((select realtime.topic()) = 'account:' || (select auth.uid())::text);
