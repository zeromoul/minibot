---
name: daily-report
description: 汇总今日对话与记忆，生成结构化日报
trigger: 日报|今日总结|daily report
---
1. 先用 recall 工具召回关于"今天/今日"的记忆，必要时 web_fetch 补充外部信息。
2. 按【结论 → 要点（≤5 条）→ 待办】三段输出，总长不超过 600 字。
3. 直接给出日报正文，不要复述本指令。
