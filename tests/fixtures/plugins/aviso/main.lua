poimen.on("session.exited", function(event)
  poimen.notify("Terminó la sesión " .. event.uid)
end)
