# 删除子频道公告（2022年3月15日后废弃）

> 源: https://bot.q.qq.com/wiki/develop/api-v2/server-inter/channel/content/announces/delete_channel_announces.html

# 删除子频道公告（2022年3月15日后废弃）

## 接口

```
DELETE /channels/{channel_id}/announces/{message_id}
```

1

## 功能描述

用于删除子频道 `channel_id` 下指定 `message_id` 的子频道公告（）。

* **此接口在 APP `v8.8.65` 后不保证完全兼容并且2022年3月15日后会废弃，如需此功能请使用 [删除精华消息](/wiki/develop/api-v2/server-inter/channel/content/pins/delete_pins_message.html)**
* `message_id` 有值时，会校验 `message_id` 合法性，若不校验校验 `message_id`，请将 `message_id` 设置为 `all`。

## Content-Type

```
application/json
```

1

## 返回

成功返回 HTTP 状态码 `204`。

## 错误码

详见[错误码](/wiki/develop/api-v2/openapi/error/error.html)。

## 示例

请求数据包

```
DELETE /channels/123456/announces/112233
```

1