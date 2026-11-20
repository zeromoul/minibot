# 接口文档索引

> 源: https://bot.q.qq.com/wiki/develop/api-v2/autogen/

# 接口文档索引

## 接口

### 消息/单聊消息

* [POST /v2/users/{user\_openid}/stream\_messages](/wiki/develop/api-v2/autogen/api/v2_users_user_openid_stream_messages.post.html) — 流式发送单聊消息
* [DELETE /v2/users/{user\_openid}/messages/{message\_id}](/wiki/develop/api-v2/autogen/api/v2_users_user_openid_messages_message_id.delete.html) — 撤回单聊消息
* [POST /v2/users/{user\_openid}/messages](/wiki/develop/api-v2/autogen/api/v2_users_user_openid_messages.post.html) — 发送单聊消息

### 消息/群消息

* [DELETE /v2/groups/{group\_openid}/messages/{message\_id}](/wiki/develop/api-v2/autogen/api/v2_groups_group_openid_messages_message_id.delete.html) — 撤回群聊消息
* [POST /v2/groups/{group\_openid}/messages](/wiki/develop/api-v2/autogen/api/v2_groups_group_openid_messages.post.html) — 发送群聊消息

### 消息/富媒体

* [POST /v2/groups/{group\_openid}/files](/wiki/develop/api-v2/autogen/api/v2_groups_group_openid_files.post.html) — 群聊富媒体上传
* [POST /v2/users/{user\_openid}/files](/wiki/develop/api-v2/autogen/api/v2_users_user_openid_files.post.html) — 单聊富媒体上传
* [POST /v2/groups/{group\_id}/upload\_prepare](/wiki/develop/api-v2/autogen/api/v2_groups_group_id_upload_prepare.post.html) — 群聊富媒体预上传
* [POST /v2/groups/{group\_id}/upload\_part\_finish](/wiki/develop/api-v2/autogen/api/v2_groups_group_id_upload_part_finish.post.html) — 群聊分片上传完成
* [POST /v2/users/{user\_id}/upload\_prepare](/wiki/develop/api-v2/autogen/api/v2_users_user_id_upload_prepare.post.html) — 单聊富媒体预上传
* [POST /v2/users/{user\_id}/upload\_part\_finish](/wiki/develop/api-v2/autogen/api/v2_users_user_id_upload_part_finish.post.html) — 单聊分片上传完成

### 互动/自定义菜单

* [GET /v2/menu](/wiki/develop/api-v2/autogen/api/v2_menu.get.html) — 查询全局自定义菜单
* [PUT /v2/menu](/wiki/develop/api-v2/autogen/api/v2_menu.put.html) — 修改全局自定义菜单

### 互动/指令面板

* [GET /v2/panels](/wiki/develop/api-v2/autogen/api/v2_panels.get.html) — 查询指令面板列表
* [POST /v2/panels](/wiki/develop/api-v2/autogen/api/v2_panels.post.html) — 创建指令面板
* [PUT /v2/panels/{panel\_id}/target](/wiki/develop/api-v2/autogen/api/v2_panels_panel_id_target.put.html) — 修改指令面板关联对象
* [GET /v2/panels/{panel\_id}](/wiki/develop/api-v2/autogen/api/v2_panels_panel_id.get.html) — 查询指令面板详情
* [PUT /v2/panels/{panel\_id}](/wiki/develop/api-v2/autogen/api/v2_panels_panel_id.put.html) — 修改指令面板
* [DELETE /v2/panels/{panel\_id}](/wiki/develop/api-v2/autogen/api/v2_panels_panel_id.delete.html) — 删除指令面板

### 互动/互动回调

* [PUT /interactions/{interaction\_id}](/wiki/develop/api-v2/autogen/api/interactions_interaction_id.put.html) — 互动事件响应

### QQ频道/频道管理

* [GET /channels/{channel\_id}](/wiki/develop/api-v2/autogen/api/channels_channel_id.get.html) — 获取子频道详情
* [PATCH /channels/{channel\_id}](/wiki/develop/api-v2/autogen/api/channels_channel_id.patch.html) — 修改子频道
* [DELETE /channels/{channel\_id}](/wiki/develop/api-v2/autogen/api/channels_channel_id.delete.html) — 删除子频道
* [GET /guilds/{guild\_id}](/wiki/develop/api-v2/autogen/api/guilds_guild_id.get.html) — 获取频道详情
* [GET /guilds/{guild\_id}/channels](/wiki/develop/api-v2/autogen/api/guilds_guild_id_channels.get.html) — 获取子频道列表
* [POST /guilds/{guild\_id}/channels](/wiki/develop/api-v2/autogen/api/guilds_guild_id_channels.post.html) — 创建子频道

### 用户/机器人

* [GET /users/@me](/wiki/develop/api-v2/autogen/api/users_me.get.html) — 获取机器人详情
* [GET /users/@me/guilds](/wiki/develop/api-v2/autogen/api/users_me_guilds.get.html) — 获取机器人频道列表

### 用户/网关

* [GET /gateway](/wiki/develop/api-v2/autogen/api/gateway.get.html) — 获取通用 WSS 接入点

### 用户/机器人管理

* [POST /v2/generate\_url\_link](/wiki/develop/api-v2/autogen/api/v2_generate_url_link.post.html) — 生成分享链接

### 用户/用户信息

* [GET /v2/users/{user\_openid}/info](/wiki/develop/api-v2/autogen/api/v2_users_user_openid_info.get.html) — 获取用户基本信息

### QQ群/群信息

* [GET /v2/groups/{group\_openid}/info](/wiki/develop/api-v2/autogen/api/v2_groups_group_openid_info.get.html) — 获取群基本信息
* [GET /v2/groups/{group\_openid}/bot\_state](/wiki/develop/api-v2/autogen/api/v2_groups_group_openid_bot_state.get.html) — 获取机器人群内状态

### QQ群/群成员

* [GET /v2/groups/{group\_openid}/members](/wiki/develop/api-v2/autogen/api/v2_groups_group_openid_members.get.html) — 获取群成员列表
* [GET /v2/groups/{group\_openid}/members/{member\_openid}](/wiki/develop/api-v2/autogen/api/v2_groups_group_openid_members_member_openid.get.html) — 获取群成员信息
* [POST /v2/groups/{group\_openid}/batch\_remove\_members](/wiki/develop/api-v2/autogen/api/v2_groups_group_openid_batch_remove_members.post.html) — 群成员批量移除

### QQ群/入群申请

* [GET /v2/groups/{group\_openid}/join\_request\_list](/wiki/develop/api-v2/autogen/api/v2_groups_group_openid_join_request_list.get.html) — 入群申请列表拉取
* [POST /v2/groups/{group\_openid}/approval\_join\_request/{member\_openid}](/wiki/develop/api-v2/autogen/api/v2_groups_group_openid_approval_join_request_member_openid.post.html) — 入群申请审批
* [POST /v2/groups/join\_approval\_strategy](/wiki/develop/api-v2/autogen/api/v2_groups_join_approval_strategy.post.html) — 创建入群自动审批策略
* [PATCH /v2/groups/join\_approval\_strategy/{strategy\_id}](/wiki/develop/api-v2/autogen/api/v2_groups_join_approval_strategy_strategy_id.patch.html) — 修改入群自动审批策略
* [POST /v2/groups/join\_approval\_strategy/{strategy\_id}/execute](/wiki/develop/api-v2/autogen/api/v2_groups_join_approval_strategy_strategy_id_execute.post.html) — 执行入群自动审批策略
* [POST /v2/groups/join\_approval\_strategy/{strategy\_id}/whitelist\_users](/wiki/develop/api-v2/autogen/api/v2_groups_join_approval_strategy_strategy_id_whitelist_users.post.html) — 修改入群自动审批策略的白名单号码
* [GET /v2/groups/join\_approval\_strategy](/wiki/develop/api-v2/autogen/api/v2_groups_join_approval_strategy.get.html) — 查询入群自动审批策略列表
* [DELETE /v2/groups/join\_approval\_strategy/{strategy\_id}](/wiki/develop/api-v2/autogen/api/v2_groups_join_approval_strategy_strategy_id.delete.html) — 删除入群自动审批策略

### QQ群/群黑名单

* [GET /v2/groups/{group\_openid}/member\_blacklist](/wiki/develop/api-v2/autogen/api/v2_groups_group_openid_member_blacklist.get.html) — 群黑名单查询
* [POST /v2/groups/{group\_openid}/member\_blacklist](/wiki/develop/api-v2/autogen/api/v2_groups_group_openid_member_blacklist.post.html) — 群黑名单操作

### QQ群/群禁言

* [GET /v2/groups/{group\_openid}/restrict\_chat\_setting](/wiki/develop/api-v2/autogen/api/v2_groups_group_openid_restrict_chat_setting.get.html) — 查询群禁言状态
* [POST /v2/groups/{group\_openid}/restrict\_chat\_setting](/wiki/develop/api-v2/autogen/api/v2_groups_group_openid_restrict_chat_setting.post.html) — 设置群成员禁言

## 事件

### 通用/互动

* [INTERACTION\_CREATE](/wiki/develop/api-v2/autogen/event/interaction_create.html) — 互动事件

### 通用/订阅消息

* [SUBSCRIBE\_MESSAGE\_STATUS](/wiki/develop/api-v2/autogen/event/subscribe_message_status.html) — 订阅消息授权状态变更

### 好友/好友关系

* [FRIEND\_ADD](/wiki/develop/api-v2/autogen/event/friend_add.html) — 用户添加好友
* [FRIEND\_DEL](/wiki/develop/api-v2/autogen/event/friend_del.html) — 用户删除好友

### 消息/单聊消息

* [C2C\_MESSAGE\_CREATE](/wiki/develop/api-v2/autogen/event/c2c_message_create.html) — 单聊消息事件

### 好友/消息接收开关

* [C2C\_MSG\_RECEIVE](/wiki/develop/api-v2/autogen/event/c2c_msg_receive.html) — 单聊消息接收开启
* [C2C\_MSG\_REJECT](/wiki/develop/api-v2/autogen/event/c2c_msg_reject.html) — 单聊消息接收关闭

### QQ群/机器人

* [GROUP\_ADD\_ROBOT](/wiki/develop/api-v2/autogen/event/group_add_robot.html) — 机器人加入群聊
* [GROUP\_DEL\_ROBOT](/wiki/develop/api-v2/autogen/event/group_del_robot.html) — 机器人退出群聊
* [GROUP\_JOIN\_REQUEST](/wiki/develop/api-v2/autogen/event/group_join_request.html) — 用户申请加群事件

### QQ群/消息接收开关

* [GROUP\_MSG\_RECEIVE](/wiki/develop/api-v2/autogen/event/group_msg_receive.html) — 群聊消息接收开启
* [GROUP\_MSG\_REJECT](/wiki/develop/api-v2/autogen/event/group_msg_reject.html) — 群聊消息接收关闭

### 消息/群聊消息

* [GROUP\_AT\_MESSAGE\_CREATE](/wiki/develop/api-v2/autogen/event/group_at_message_create.html) — 群@机器人消息
* [GROUP\_MESSAGE\_CREATE](/wiki/develop/api-v2/autogen/event/group_message_create.html) — 群消息（全量模式）

### QQ群/群成员

* [GROUP\_MEMBER\_ADD](/wiki/develop/api-v2/autogen/event/group_member_add.html) — 群成员加入
* [GROUP\_MEMBER\_REMOVE](/wiki/develop/api-v2/autogen/event/group_member_remove.html) — 群成员退出

### QQ频道/频道管理

* [GUILD\_CREATE](/wiki/develop/api-v2/autogen/event/guild_create.html) — 频道创建
* [GUILD\_UPDATE](/wiki/develop/api-v2/autogen/event/guild_update.html) — 频道更新
* [GUILD\_DELETE](/wiki/develop/api-v2/autogen/event/guild_delete.html) — 频道解散
* [CHANNEL\_CREATE](/wiki/develop/api-v2/autogen/event/channel_create.html) — 子频道创建
* [CHANNEL\_UPDATE](/wiki/develop/api-v2/autogen/event/channel_update.html) — 子频道更新
* [CHANNEL\_DELETE](/wiki/develop/api-v2/autogen/event/channel_delete.html) — 子频道删除