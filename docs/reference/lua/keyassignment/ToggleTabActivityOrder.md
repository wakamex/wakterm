# `ToggleTabActivityOrder`

Switches the current window's tab bar between its own tab order and activity order, which shows the tabs by when one of their agents last got a message or completed a turn, newest first. A message counts whether you or another agent sent it, and also when it joins a turn that is already running. The work an agent does during a turn does not move its tab. A tab whose agents have done neither yet sorts by when the newest of them started its turn, or was adopted if it has not started one, so a new agent sorts among the recently active tabs. An agent that starts a new session, as with `/clear` or `/new`, keeps its tab's place until it gets a message or completes a turn there. Tabs without an agent follow in their own order. The tabs themselves do not move, so other windows and clients keep their order, and tab numbers in key assignments such as `ActivateTab` follow the order the tab bar shows.

While the tab bar shows activity order, closing or parking the active tab activates its neighbor in that order: the tab after it, or the one before it when it was the last.

With [`ToggleUnparkOnTurnEnd`](ToggleUnparkOnTurnEnd.md), a parked tab returns when its agent completes a turn, and so appears first.

The default shortcut is Ctrl+Shift+B on Linux and Windows and Cmd+Shift+B on macOS.
