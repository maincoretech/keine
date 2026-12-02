# 工程配置 API

本页列出 Eiyashou 工程接受的 YAML 字段。先用最小配置，只有需要覆盖默认行为时才添加字段。

| 文件 | 用途 | 默认位置 |
| --- | --- | --- |
| `config.yaml` | 工程身份、入口、界面、挂载及功能开关 | 工程根目录 |
| `assets.yaml` | 素材 ID、文件路径、标签与固定增益 | 工程根目录，可用 `script.assets` 指定 |
| `characters.yaml` | 角色 ID、显示名、颜色与 Editor 预置 | 工程根目录，可用 `script.characters` 指定 |
| `objects.yaml` | 迁移后的对象及分组前缀映射 | 可选，由 `script.objects` 指定 |

## config.yaml

```yaml
title: My Story
project: { id: my-story }
adapter: { script: keine }
```

这个工程从 `scene start` 开始。开发时 `title` 和 `project.id` 可以省略，发行时必须设置稳定的 `project.id`。Eiyashou 工程应显式写 `adapter.script: keine`，因为省略脚本类型会沿用旧配置的 WebGAL 默认值。

### 工程与鉴赏

| 字段 | 类型 | 默认值 | 含义与限制 |
| --- | --- | --- | --- |
| `title` | 字符串 | `Kēne` | 游戏标题。 |
| `title_background` | 字符串 | `bg` | 主菜单背景，可填 `backgrounds` 的素材 ID 或挂载中的逻辑路径。 |
| `project.id` | 字符串 | 空 | 发行存档和用户数据的身份。最多 64 个字符，以小写 ASCII 字母开头，以字母或数字结尾，中间可用小写字母、数字和连字符。发行后继续使用同一个 ID。 |
| `project.bundle_identifier` | 字符串 | 空，由发行工具派生 | 应用标识。自定义时用至少三段的反向域名，总长不超过 255 个字符。每段可用 ASCII 字母、数字和连字符，且以字母或数字开头、结尾。平台细节见[发行指南](release.md)和 [Android 指南](android.md)。 |
| `project.icon` | 字符串 | 空，使用默认图标 | 工程根目录内的正方形 PNG 或 WebP 路径。发布工具生成各平台图标。 |
| `project.description` | 字符串 | 空 | 工程简介。 |
| `features.extra` | 布尔值 | `false` | 在标题界面显示鉴赏入口。 |
| `extra.cg_order` | 字符串列表 | `[]` | 已解锁 CG 的优先顺序，填背景素材 ID。 |
| `extra.bgm_order` | 字符串列表 | `[]` | 已解锁 BGM 的优先顺序，填音乐素材 ID。 |

鉴赏顺序只控制显示次序。剧本使用 [`extra.unlock`](language.md#鉴赏解锁) 解锁条目。

### 剧本与挂载

| 字段 | 类型 | 默认值 | 含义与限制 |
| --- | --- | --- | --- |
| `adapter.script` | 字符串 | `webgal` | 目录工程的脚本类型。Eiyashou 用 `keine`，已有 WebGAL 工程用 `webgal`。 |
| `adapter.asset` | 挂载条目列表 | `[{ path: ".", format: fs }]` | 至少一项，后挂载可覆盖同名资源或场景。 |
| `adapter.asset[].path` | 字符串 | `.` | 工程根目录内的来源目录。工程布局挂载 `assets/` 和 `scripts/`，普通素材目录直接作为素材根。 |
| `adapter.asset[].format` | 字符串 | `fs` | 目前支持 `fs` 与 `auto`，两者都读取本地目录。 |
| `adapter.store` | 字符串 | `keine` | 存档编解码器。由引擎选择，普通工程省略。 |
| `script.version` | 整数 | `2` | Eiyashou 语法版本。当前仅接受 `2`，普通工程省略。 |
| `script.entry` | 字符串 | `start` | Eiyashou 开场场景的 ID。必须能在剧本里找到同名场景。 |
| `script.assets` | 字符串 | `assets.yaml` | 素材清单的工程相对路径。 |
| `script.characters` | 字符串 | `characters.yaml` | 角色清单的工程相对路径。 |
| `script.objects` | 字符串 | 空 | 迁移生成的对象映射清单路径。普通工程省略。 |

若剧本使用 `scene opening`，在最小配置末尾加上下面两行即可。

```yaml
script:
  entry: opening
```

### 界面覆盖

布局与字号使用 1920×1080 设计空间。`%` 字段直接填写 0–100 的数值，例如 22 表示 22%。

| 字段 | 默认值 | 单位与范围 |
| --- | --- | --- |
| `layout.anchor_offset` | `30` | 立绘左右锚点的默认边缘偏移，设计像素，有限数值。 |
| `layout.sprite_height` | `825` | 默认立绘高度，设计像素，`(0, 4320]`。 |
| `layout.sprite_y_offset` | `0` | 立绘基线偏移，设计像素，有限数值，正数向上。 |
| `layout.environment_light` | `1` | 原生立绘的背景取色强度，`[0, 1]`。 |
| `layout.textbox_left` / `layout.textbox_dodge_left` | `0` / `10` | 无头像 / 有头像时的对话框左边距，`[0, 100]`%。 |
| `layout.textbox_bottom` / `layout.textbox_height` | `1` / `22` | 对话框底部距离和高度，分别为 `[0, 100]`% 和 `(0, 100]`%。 |
| `layout.namebar_bottom` | `24` | 名字栏底部距离，`[0, 100]`%。 |
| `fonts.speaker_size` / `fonts.dialogue_size` | `39` / `43` | 名字和对白字号，设计像素，`(0, 1080]`。 |
| `fonts.icon_size` / `fonts.label_size` | `19.5` / `18` | 控制栏图标和标签字号，设计像素，`(0, 1080]`。 |
| `styles.textbox_alpha` | `0.72` | 对话框背景不透明度，`[0, 1]`。 |
| `styles.typewriter_speed` | `45` | 默认打字机速度，字/秒，正数。 |
| `styles.auto_delay` | `2` | 默认自动播放延迟，秒，非负数。 |

`styles.text_reveal` 用于覆盖逐字显现的基础参数，也用于保存兼容工程的相关设置。

| 子字段 | 默认值 | 约束 |
| --- | --- | --- |
| `effect` | `instant` | `instant`、`classic`、`smooth-rise`、`smooth-drop`、`slide-left`、`slide-right`、`pop`、`flip`、`swing`、`blur`。 |
| `duration` | `0` | 秒，非负有限数值。 |
| `distance` | `8` | 动画偏移，有限数值。 |
| `scale` | `0.82` | 动画缩放参数，有限数值。 |
| `rotation` | `70` | 旋转参数，有限数值。 |
| `blur` | `4` | 模糊强度，非负有限数值。 |

### 工具写入的映射

原生项目在 `assets.yaml` 维护素材。发行器把解析后的素材路径和增益写进包内的 `config.yaml`，已有兼容工程也可直接使用这些映射。

| 字段 | 类型 | 键和值 |
| --- | --- | --- |
| `assets.backgrounds`、`assets.figures`、`assets.voices`、`assets.bgm`、`assets.effects`、`assets.videos`、`assets.luts` | 字符串到字符串的映射 | 素材 ID → 素材挂载内的逻辑路径，例如 `background/room.webp`。 |
| `audio.bgm_gain_db`、`audio.voice_gain_db`、`audio.effect_gain_db` | 字符串到数值的映射 | 解析后的逻辑路径 → 固定增益，范围 `[-60, 12]` dB。 |

这些映射默认为空。注意音效在 `assets.yaml` 下叫 `se`，在 `config.yaml` 的运行时映射下叫 `assets.effects`。

## assets.yaml

清单按素材类别列出 ID。原生工程即使暂时没有素材，也要提供此文件，可以写 `{}`。

```yaml
backgrounds:
  room: assets/background/room.webp
figures:
  rin_smile: assets/figure/rin_smile.webp
bgm:
  theme: { path: assets/bgm/theme.opus, tags: [opening], gain_db: -3 }
```

| 类别 | 内容 |
| --- | --- |
| `backgrounds` | 背景、主菜单图和可解锁 CG。 |
| `figures` | 立绘、头像和序列帧素材。 |
| `voices` / `bgm` / `se` | 语音、背景音乐和音效。 |
| `videos` | 视频。 |
| `particles` | 粒子纹理。 |
| `luts` | 调色 LUT。 |

每项可以直接填路径，也可以写成映射。

| 素材字段 | 类型 | 默认值与限制 |
| --- | --- | --- |
| `path` | 字符串 | 必填。 |
| `tags` | 字符串列表 | `[]`，供 Editor 整理素材。 |
| `gain_db` | 数值 | `0`，范围 `[-60, 12]` dB。语音、音乐和音效可用，播放时应用固定增益。 |

素材增益与剧本音量、玩家音量和淡入淡出相乘。Editor 的离线分析与试听见[音频素材校准](editor.md#音频素材校准)。

路径从**工程根目录**计算，必须指向挂载可读的项目文件。一个类别内的两个 ID 不能指向同一个文件。正式发行的独立图片和音频使用 WebP 和 Ogg Opus。各命令如何引用 ID 见[语言指南](language.md)。

## characters.yaml

没有角色时写 `characters: {}`。角色 ID 用于剧本中，例如 `rin: "早上好。"`。

```yaml
characters:
  rin:
    name: 凛
    color: "#BAEBFF"
    avatar: rin_smile
    expressions: { smile: [rin_smile] }
    display: { position: right, height_percent: 85 }
```

| 角色字段 | 类型 | 默认值 | 含义 |
| --- | --- | --- | --- |
| `name` | 字符串 | 必填 | 非空的显示名。 |
| `color` | 字符串 | 空 | 名字颜色，格式为 `"#RRGGBB"`，引号保留 `#`。 |
| `avatar` | 字符串 | 空 | Editor 使用的头像素材 ID。 |
| `expressions` | 映射 | `{}` | 表情 ID → 立绘素材 ID 列表，供 Editor 插入命令。 |
| `display` | 映射 | 空 | Editor 显示预置，通过显式命令写入剧本。 |

| `display` 子字段 | 默认值 | 含义与限制 |
| --- | --- | --- |
| `position` | `center` | `left`、`center` 或 `right`。 |
| `x` / `y` | `0` / `0` | 整数偏移，单位为设计像素。 |
| `height_percent` | 空，自然尺寸 | 视口高度百分比，整数 `1–400`，也可填 `null`。 |
| `enter` | 空 | `enter`、`enter_from_bottom`、`enter_from_left` 或 `enter_from_right`。 |
| `exit` | 空 | `exit`。 |
| `duration_ms` | `500` | 整数毫秒，`0–60000`。 |

## objects.yaml

`migrate` 按需生成此文件。设置 `script.objects` 后，Loader 在编译时解析映射，以保留原工程的对象身份和分组。

```yaml
objects:
  rin: legacy-rin
prefixes:
  stage: legacy-stage/
```

| 字段 | 默认值 | 含义 |
| --- | --- | --- |
| `objects` | `{}` | 剧本对象 ID → 运行时对象 ID。 |
| `prefixes` | `{}` | 剧本中的分组前缀 → 运行时分组前缀。 |

键使用 ASCII 字母、数字和下划线，以字母或下划线开头。同一张映射表中的目标值必须非空且不重复。

## 字段校验

用 `cargo validate /path/to/project` 检查字段值、入口和资源引用。当前 `config.yaml` 容忍未知键，拼错可选字段时可能继续使用默认值。素材类别及角色清单中的部分未知字段会被忽略并报告警告。素材条目映射、`display` 和 `objects.yaml` 会拒绝额外字段。

配置字段、默认值或校验规则有变化时，在同一次修改中同步本页。字段定义见 [Core 配置类型](../../crates/core/src/config.rs)，清单与路径校验见 [Loader](../../crates/loader/src/content/native.rs)。
