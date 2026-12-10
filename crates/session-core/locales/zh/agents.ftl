# STATUS: llm-generated, unreviewed — pending native-speaker QA

agent-output-withheld = 我无法提供该回答，因为其中提到了我无法为您核实的信息。请换一种方式提问，或联系支持人员。
agent-output-redacted = [已移除]
agent-error-name-taken = 你的账户中已有同名个人智能体。请更换名称。
agent-error-name-invalid = 请输入不超过 80 个字符且不含控制字符的名称。
agent-error-active-limit = 已达到个人智能体 启用数量上限。请先停用一个智能体，再创建新的智能体。
agent-error-not-found = 你无法访问此智能体。
agent-error-id-missing = 请求中缺少智能体ID。
agent-memory-error-kind = 请选择偏好、项目或事实作为记忆类型。
agent-memory-error-empty = 记忆内容不能为空。
agent-memory-error-id-missing = 请求中缺少智能体ID 或记忆 ID。

# What a website visitor reads next to the secure field when an identity
# verifier (#95) asks for the code it sent. Worded the same whether or not
# the address is registered, so it reveals neither.
agent-verifier-code-sent = 如果此地址已在我们这里注册，我们已向其发送了验证码。请在此输入验证码。
agent-verifier-code-again = 请输入我们发送给您的验证码。

# What a website visitor reads when the public agent endpoint refuses a
# request (#92): the agent's budget is spent, or a rate limit was hit.
agent-embed-unavailable = 此助手暂时不可用。请稍后再试，或使用本网站的其他联系方式。
agent-embed-rate-limited = 您发送消息的速度超过了此助手的接收速度。请等待 { $seconds } 秒后再试。

agent-embed-decision-for-staff = 此请求正在等待我们的工作人员处理。一旦做出决定，您将在此处看到答复。
agent-embed-not-waiting = 助手目前没有在等待您的回答。请重新加载对话。
agent-embed-message-waiting = 您的上一条消息仍在等待助手处理。请等待其答复后再发送新消息。

agent-a2a-input-required = 合作服务还需要一项信息才能继续。请在此输入；该信息只会发送给该服务。
agent-error-inactive = 此智能体已停用。请先启用它，再开始对话。
agent-action-chat = 聊天
agent-action-chat-opening = 正在打开聊天…
agent-activity-session-started = 已开始与智能体聊天。

agent-workspace-error-unavailable = 智能体的持久存储不可用。请管理员检查沙箱服务。
agent-workspace-error-conflict = 工作区正忙或已更改。请刷新，并在智能体空闲时重试。
agent-workspace-error-not-found = 未找到该条目。请刷新目录。
agent-workspace-error-too-large = 文件或目录超过工作区限制。请使用更小的文件或目录。
agent-workspace-error-invalid = 请求无效。请检查路径后重试。
agent-workspace-error-failed = 操作失败。请刷新后重试。
agent-environment-error-unavailable = 沙箱运行器不提供代理环境。请让管理员配置它，或保持环境关闭。
agent-environment-error-forbidden = 你不能使用代理环境。请向管理员申请“代理环境”权限。
agent-environment-error-not-found = 该代理没有可移除的环境。
agent-environment-error-conflict = 该代理没有可暂停的环境。请先启用环境。
agent-environment-error-deleting = 该代理环境正在删除。
agent-environment-error-failed = 环境操作失败。请检查沙箱运行器后重试。

# 个人智能体编辑器的“环境”标签页（docs/agents-environment.md）。
agents-environment-heading = 环境
agents-environment-enable = 开启环境
agents-environment-retry = 重试
agents-environment-help = 该智能体拥有自己的持久计算机：文件、已安装的软件和正在运行的进程会跨轮次保留。没有环境时，智能体每轮在全新的沙箱中运行。
agents-environment-status = 状态
agents-environment-state-provisioning = 正在预配
agents-environment-state-running = 运行中
agents-environment-state-suspended = 已暂停
agents-environment-state-failed = 失败
agents-environment-state-deleting = 正在删除
agents-environment-state-absent = 不存在
agents-environment-status-unknown = 未知
agents-environment-suspend = 立即暂停
agents-environment-delete = 删除环境…
agents-environment-delete-title = 删除该环境？
agents-environment-delete-warning = 环境将被彻底删除：其中所有文件、已安装的程序和正在运行的进程都会丢失。此操作无法撤销。
agents-environment-delete-confirm = 删除环境
agents-environment-reload = 重新加载环境
agents-environment-error-load = 无法加载环境状态。请重新加载后重试。

agent-workspace-heading = 工作区
agent-workspace-intro = 此工作区中的文件会在智能体的多次运行之间保留。您可以下载文件进行查看。
agent-workspace-reload = 重新加载工作区
agent-workspace-unavailable = 持久存储不可用。请联系管理员检查沙箱服务。
agent-workspace-busy = 此智能体正在使用工作区。文件可能发生变化。智能体空闲时，您可以上传文件、创建文件夹或删除内容。
agent-workspace-empty = 此文件夹为空。
agent-workspace-root = 工作区根目录
agent-workspace-folder = 文件夹
agent-workspace-size-missing = 文件大小不可用
agent-workspace-modified = 修改时间：{ $when }
agent-workspace-upload = 上传文件
agent-workspace-file = 文件
agent-workspace-upload-limit = 请选择不超过 50 MiB 的文件。
agent-workspace-create-folder = 创建文件夹
agent-workspace-folder-name = 文件夹名称
agent-workspace-delete = 删除
agent-workspace-delete-confirm = 删除“{ $name }”？文件夹必须为空。
agent-workspace-more = 加载更多文件
agent-workspace-error-load = 无法加载工作区。请重新加载后重试。
agent-workspace-error-save = 无法保存更改。请重新加载工作区后重试。
agent-workspace-notice-saved = 工作区已更新。
