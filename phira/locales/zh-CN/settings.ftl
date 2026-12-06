
label = 设置

general = 通用
audio = 音频
chart = 谱面
debug = 调试
about = 关于
theme = 主题

item-lang = 语言
item-fullscreen = 全屏模式
item-secondary-display = 启用副屏显示
item-secondary-display-sub = 在计算机的副屏显示游玩信息等内容。该功能仅 Windows 平台可用，启用后会在副屏显示一个全屏窗口（未连接副屏时不显示，连接后立即显示，断开后自动关闭）。
item-offline = 离线模式
item-offline-sub = 在离线模式下将不能上传成绩
item-server-status = 服务器状态
item-server-status-sub = 转到网页查看服务器状态
check-status = 查看
item-mp = 多人游戏
item-mp-sub = 启用多人游戏
item-mp-addr = 多人游戏服务器
item-mp-addr-sub = 服务器地址，'主机:端口'
item-mp-addr-invalid = 无效的服务器地址
mp-server-page = 多人服务器
mp-server-none = 未选择服务器
mp-server-current = 当前
mp-server-name-title = 服务器名称
mp-server-name-prompt = 输入服务器名称
mp-server-name-empty = 服务器名称不能为空
mp-server-address-title = 服务器地址
mp-server-address-prompt = 输入主机:端口地址
mp-server-address-duplicate = 该服务器地址已存在
mp-server-added = 已添加服务器地址
mp-server-name-updated = 已更新服务器名称
mp-server-address-updated = 已更新服务器地址
mp-server-deleted = 已删除服务器地址
mp-server-selected = 已选择服务器地址
mp-server-rename = 修改名称
mp-server-edit-address = 修改地址
mp-server-delete = 删除
mp-server-delete-confirm = 要删除这个多人服务器吗？
item-lowq = 低画质模式
item-lowq-sub = 建议在画面卡顿时启用
item-clear-cache = 清除缓存
item-cache-size-loading = 加载中…
item-cache-size = 缓存大小：{ $size }
item-clear-cache-btn = 清除
item-cache-cleared = 缓存已清除
item-insecure = 不安全模式
item-insecure-sub = 当无法使用在线功能时可尝试该功能。这会使得你的连接不安全！
item-enable-anys = 启用 Anys
item-enable-anys-sub = 使用 Anys 网关以提升连接质量
item-anys-gateway = Anys 网关
item-anys-gateway-sub = Anys 网关地址
item-anys-gateway-invalid = 无效的网关地址

item-adjust = 自动对齐时间
item-adjust-sub = 自动调整延迟以同步音乐和谱面
item-music = 音乐音量
item-sfx = 音效音量
item-bgm = BGM 音量
item-use-system-inputbox = 使用系统输入框
item-use-system-inputbox-sub = 启用后游戏将不再接管输入框，所有文字输入均由系统提供
item-web-select = 启用外部网页点歌
item-web-select-sub = 启用后可以使用其它设备访问 { $addr } 点歌
item-web-select-failed = 无法启动外部网页点歌服务

item-cali = 调整延迟
item-preferred-sample-rate = 首选采样率
preferred-sample-rate-default = 系统默认
item-audio-buffer-size = 音频缓冲区大小

item-show-acc = 显示实时准度
item-show-avg-fps = 显示平均帧率
item-show-avg-fps-sub = 在结算界面显示平均帧率
item-ap-fc-indicator = AP/FC（全完美/全连）指示器
item-ap-fc-indicator-sub = 使用判定线颜色显示全 AP/FC 状态
item-dc-pause = 双击暂停
item-dhint = 双押提示
item-dhint-sub = 同时触线的音符将会被高亮
item-opt = 激进优化
item-opt-sub = 采用激进的优化策略，提升性能但可能导致部分谱面显示出错
item-use-keyboard = 使用键盘游玩
item-use-keyboard-sub = 开启后可以使用键盘进行游戏，但成绩无法上传

item-auto-record = 自动录制回放
item-auto-record-sub = 自动保存回放，可在首页 → 回放中查看
item-prefer-reduced-motion = 减少动画效果
item-prefer-reduced-motion-sub = 减少动画和视觉特效
item-watch-tutorial = 观看教学
item-watch-tutorial-sub = 进入新手教程
item-watch-tutorial-btn = 进入
item-speed = 速度
item-note-size = 音符大小

item-chart-debug = 谱面调试
item-chart-debug-sub = 显示判定线编号和朝向
item-touch-debug = 触摸调试
item-touch-debug-sub = 游玩过程中显示触摸点

load-cali-failed = 音频被流萤吃掉了

item-dynamic-bg = 动态背景
item-dynamic-bg-sub = 强制启用所有谱面的实时演算动态背景
dynamic-bg-off = 关闭
dynamic-bg-static = 固定亮度
dynamic-bg-dynamic = 动态亮度

about-content =
  Phira-Firefly v{ $version }

  Phira-Firefly 是一款玩法基于 Phigros 的非商业社区音乐游戏，使用 Rust 开发，由小天是个小男娘基于开源代码修改。

  BiliBili 账号：@Phira官方 & @小天不是小男娘
  QQ 频道：r48eajexth

  推荐加入 QQ 频道以获取最新消息和获得帮助！

  工作人员名单（字典序）
  开发
  { $development }

  运维
  { $operations }

  文档
  { $documentation }

  美术
  { $art }

  音乐
  { $music }

  音效
  { $audio }

  社区管理
  { $community }

  本地化
  { $localization }

  以及许多志愿谱面审核员！完整列表参见 https://phira.moe/staff

item-render-backend = 渲染后端
item-render-backend-sub = 重启后生效
item-render-backend-auto = 自动
item-render-backend-vulkan = Vulkan
item-render-backend-opengl = OpenGL
item-perf-monitor = 实时监测
item-perf-monitor-sub = 游戏中左上角显示FPS/CPU/内存/GPU/硬盘占用

item-data-manage = 数据管理
item-data-manage-sub = 管理账号、设置、谱面、资源包与主题数据
item-data-manage-btn = 进入

data-page-title = 数据管理
data-export-card-title = 数据导出
data-export-card-desc = 导出所选数据到外部文件夹
data-import-card-title = 数据导入
data-import-card-desc = 从外部文件恢复数据
data-export-page-title = 选择导出内容
data-export-start = 导出
data-export-none-selected = 请至少选择一项数据
data-export-success = 导出成功
data-export-title = 数据导出
data-exporting = 正在导出数据
data-export-eta = 预计剩余时间：{ $time }
data-export-eta-calc = 预计剩余时间：计算中…
data-category-account = 游戏账号
data-category-account-sub = 账号资料与角色信息
data-category-settings = 设置
data-category-settings-sub = 游戏配置与偏好设置
data-category-charts = 谱面
data-category-charts-sub = 谱面列表与本地谱面文件
data-category-respack = 资源包
data-category-respack-sub = 已导入的资源包文件
data-category-themes = 主题
data-category-themes-sub = 已导入的主题文件

data-import-title = 数据导入
data-importing = 正在导入数据
data-keep-open = 请勿关闭游戏
data-import-invalid = 无效的数据文件
data-import-none = 数据包中没有可导入的内容
data-import-done-title = 导入完成
data-import-done = 数据已导入，请重启游戏以应用更改。
data-import-done-ok = 确定
data-import-restart-failed = 无法自动重启，请手动重启游戏
data-transfer-card-title = 跨设备传输数据
data-transfer-card-desc = 在同一局域网内的设备之间传输数据
data-transfer-title = 跨设备传输
data-transfer-send = 作为发送设备
data-transfer-send-desc = 选择数据并等待另一台设备接收
data-transfer-receive = 作为接收设备
data-transfer-receive-desc = 搜索局域网内正在等待发送的设备
data-transfer-next = 下一步
data-transfer-start = 开始传输
data-transferring = 正在传输数据
data-transfer-done = 传输完成
data-send-failed = 无法启动发送端
data-receive-failed = 无法启动接收端
data-waiting-title = 等待设备连接
data-waiting-code = 配对码
data-waiting-hint = 请在接收设备上输入该配对码
data-waiting-preparing = 正在准备数据…
data-waiting-connected = 已连接的设备
data-waiting-none = 暂无设备连接
data-waiting-sender-start = 已连接，等待发送端开始传输…
data-receiving-title = 选择发送设备
data-receiving-searching = 正在搜索局域网内的设备…
data-downloading = 正在下载数据
data-pair-code-title = 输入配对码
data-pair-code-prompt = 请输入发送设备上显示的配对码
data-pair-failed = 配对失败，请检查配对码
data-waiting-page-title = 跨设备传输
data-conflict-title = 冲突数据
data-conflict-sub = 同名数据已存在时
data-conflict-overwrite = 覆盖
data-conflict-ignore = 忽略
