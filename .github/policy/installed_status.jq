# GitHub returns individual statuses newest first, with the publisher on each entry.
first(.[][] | select(.context == "Poimen / installed beta")) |
  .state == "success" and
  .creator.type == "Bot" and .creator.login == $bot and
  .description == $tuple and
  ((.target_url // "") | test("^https://github.com/poimEngine/poimen-dist/actions/runs/[0-9]+$"))
