# 兼容输入

Kēne 使用 Eiyashou 编写原生剧本，也能读取下面列出的 LetsGal 和 WebGAL 内容。
导入会转换为 Kēne 的引擎指令，不会运行原引擎或它的插件。
兼容 JSON 在 Editor 中只读；要继续编辑，请用 `migrate` 转换为原生工程。

## LetsGal

支持常用的剧本、角色和舞台功能，但不是所有 LetsGal 工程都能直接转换。
LetsGal 和 WebGAL 共用普通工程的运行、校验和迁移入口。LetsGal 的剧本热重载读取保存后的源文件。
旧的 `dev --sync` 光标跟随入口已移除。

### 已支持

支持结构化比较条件、`and/or`、空目标选项继续执行、选项内按顺序赋值，以及 fragment 返回。
条件只在选择分支前求值一次，分支内改变量不会再触发另一分支。
差分/条件换图会登记所有候选素材；常用 JSON 富文本样式、非循环 BGM、静态头像对白
和 stage 全舞台幕布会保留对应行为。未静音的未知时间轴轨道或事件会报错。
原生粒子控制和 blink/talk 帧序列见 [语言](language.md#常用动态效果)。

- 识别 Studio 工程，读取 chapters、scenes、characters、资源清单与默认界面配置。
- 支持舞台轨道、关键帧和事件，以及镜头、场景层、分层立绘、皮肤/视口高度、对焦、音频和退格。
- 镜头、角色、场景层和已支持舞台属性的时间轴共用一个时钟。
- 支持跨 fragment/章节调用、waitForInput、repeat/muted/playbackRate 与已映射默认壳行为。

### 迁移后的工程

`migrate` 输出原生清单和脚本；转换失败时不生成最终目标工程。

- 迁移按源文件分组输出 `.shou`，保留文件名与子目录；同源文件的多个 fragment 仍放在一起。LetsGal `project.json` 生成的入口/调度放在小型 `main.shou`，重名路径加数字后缀。跨文件 `goto` / `call` 仍按全项目 scene ID 连接，初始变量放在入口文件。
- 默认线性主 fragment 结束时补下一章 `goto`，最后一章补 `story.end()`；辅助 fragment 和章节预处理仍返回，高级调度沿用调度图。见 [LetsGal 执行规则](https://docs.avg-engine.com/reference/script-json)。
- 对象 ID 重命名后通过 `objects.yaml` 恢复引擎分组；粒子纹理进资源清单。
- 场景背景按源资源分类进入 `backgrounds`；分层绘制仍使用 `sprite`，不因此改成立绘资源。同一分类下的源文件只复制一次。
- 资源文件保留源文件名与分类内子目录，引用 ID 独立编号；大小写重名加短数字后缀，不覆盖。后续格式转换仅改变扩展名。
- 重置镜头迁移为一条 `camera.reset(all)`，保留动画时长、缓动与等待；不展开默认特效字段。
- 保留补间字段、等待时序和已支持的随机参数；一条镜头动作仍对应一个 Block。

### 需要手动修改或暂不支持

扩展函数条件、`contains` 等未支持操作、角色名称变体、复合头像、
高级粒子随机/空间参数及独立语音 loop/fade 无法直接转换，迁移时会提示手动改写。
原生 `talk` 跟随文字逐字显示，不支持音频驱动口型，也不共享上游差分部件的状态。
未知或缺失的宿主扩展会报错，不加载 Studio/Electron 插件。

实现见 [`letsgal adapter`](../../crates/loader/src/adapter/project/letsgal.rs)，时间轴测试位于 `tests/fixtures/`。
完整官方示例只保留在本机，不把其中的商业资源提交到仓库。

## WebGAL（冻结）

保持现有兼容行为，只修安全、崩溃、数据丢失和 Kēne 引入的明确回归。
不再添加新的 WebGAL 功能，也不跟进后续版本的新语法。
迁移为 `.shou` 时，同一说话人的相邻无配音续写合成一句，原有手动推进点写成 `[wait]`。
换人、配音或剧情动作需要保留各自的对白时，续写转成独立对白。原始 WebGAL 剧本直接运行时仍按续写方式显示。

```text
已支持
├── say / changeBg / changeFigure / choose / setVar / callScene / changeScene
├── 已实现的音视频、转场、动画和变换命令
├── -when：安全表达式子集；-next：不等待当前演出结束便继续执行
└── 未知命令：沿用按对白处理的规则；保留字可能提示不支持
```

### 暂不支持与已知差异

不执行任意 JavaScript 或对象表达式；不完整支持 `-continue`、CSS/React 模板、
自定义 WebGAL animation table、所有 easing/filter、Steam 桥接和上游输入验证参数。
`showVars`、`applyStyle`、`callSteam` 不会被当作已成功执行。
`-when` 的有效表达式继续使用原有 truthy 语义；无效表达式、缺失变量或除零等求值失败
会停止脚本并给出可定位的运行时诊断，不再仅记录日志后跳过动作。
图片和音视频由 Kēne 加载与播放；转换完成后仍需检查实际画面和声音。

保留已知差异：重复参数本地以后项覆盖；标签取最后定义；gallery 不保存完整 series 元数据。
`setFilter` 属于已有 Kēne 行为，不表示与 WebGAL 完全一致，也不自动支持上游新增别名。
实现与测试入口：[`webgal`](../../crates/loader/src/adapter/script/webgal.rs)、
[`coverage`](../../tests/coverage.rs)、[`fixtures`](../../tests/fixtures/webgal-showcase/)。

## 待接入的源码格式

首批是 Ren’Py `.rpy` 和 TyranoScript `.ks`，随后补 ONScripter/Ponscripter 和吉里吉里 KAG3。
下面是实现与验收参考，四个输入方向均尚未接入。
每个工程显式选择一种脚本适配器。作者按 Kēne 的工程清单组织资源，Loader 将源剧本编译为
带源码位置的动作，供 `validate`、`dev` 和 `bundle` 使用。`migrate` 复用这条编译路径，
按需写出新的 `.shou` 工程。Editor 的结构化编辑仍以 `.shou` 为入口。

| 资料 | Ren’Py | TyranoScript |
| --- | --- | --- |
| 参考版本 | [8.6.2 SDK](https://www.renpy.org/release/8.6.2)（含校验和下载），[固定源码 b31387f](https://github.com/renpy/renpy/tree/b31387f3cdc2f642d65e4ecedbea2f47587d90cc)。另以[旧跑分版本 8.5.3](https://www.renpy.org/release/8.5.3)抽查基础语义。 | [官方 V6 下载（Ver603b）](https://tyrano.jp/dl/v6)，[旧跑分固定源码 c8dbfd4](https://github.com/ShikemokuMK/tyranoscript/tree/c8dbfd492afd3d79b0954fcf4477236f5c6c4830)。SDK 与源码提交分别记录，验收时不混用结果。 |
| 词法与文件组织 | [文件、缩进与语句边界](https://www.renpy.org/doc/html/language_basics.html)，源码的 [lexer](https://github.com/renpy/renpy/blob/b31387f3cdc2f642d65e4ecedbea2f47587d90cc/renpy/lexer.py) / [parser](https://github.com/renpy/renpy/blob/b31387f3cdc2f642d65e4ecedbea2f47587d90cc/renpy/parser.py) / [AST](https://github.com/renpy/renpy/blob/b31387f3cdc2f642d65e4ecedbea2f47587d90cc/renpy/ast.py)。 | [工程目录与正文](https://tyrano.jp/usage/tutorial/moji)，[V6 标签手册](https://tyrano.jp/tag/)，源码的 [kag.parser.js](https://github.com/ShikemokuMK/tyranoscript/blob/c8dbfd492afd3d79b0954fcf4477236f5c6c4830/tyrano/plugins/kag/kag.parser.js)。核对行首 `@`、行内括号标签、引号、注释和标签位置。 |
| 执行与资源语义 | [label / jump / call / return](https://www.renpy.org/doc/html/label.html)、[menu](https://www.renpy.org/doc/html/menus.html)、[对白与文本标记](https://www.renpy.org/doc/html/text.html)、[图层](https://www.renpy.org/doc/html/displaying_images.html)、[音频](https://www.renpy.org/doc/html/audio.html)、[配音](https://www.renpy.org/doc/html/voice.html)。 | [kag.js](https://github.com/ShikemokuMK/tyranoscript/blob/c8dbfd492afd3d79b0954fcf4477236f5c6c4830/tyrano/plugins/kag/kag.js) 查入口与文件加载，[剧情与画面标签](https://github.com/ShikemokuMK/tyranoscript/blob/c8dbfd492afd3d79b0954fcf4477236f5c6c4830/tyrano/plugins/kag/kag.tag.js)和[音频标签](https://github.com/ShikemokuMK/tyranoscript/blob/c8dbfd492afd3d79b0954fcf4477236f5c6c4830/tyrano/plugins/kag/kag.tag_audio.js)查执行顺序、等待、循环和缓冲区。 |
| 对照样本 | [The Question](https://github.com/renpy/renpy/blob/b31387f3cdc2f642d65e4ecedbea2f47587d90cc/the_question/game/script.rpy)验证小型分支，[Tutorial](https://github.com/renpy/renpy/blob/b31387f3cdc2f642d65e4ecedbea2f47587d90cc/tutorial/game/script.rpy)用于挑选语法用例。 | 固定源码的 [first.ks](https://github.com/ShikemokuMK/tyranoscript/blob/c8dbfd492afd3d79b0954fcf4477236f5c6c4830/data/scenario/first.ks) 对照启动调度，[scene1.ks](https://github.com/ShikemokuMK/tyranoscript/blob/c8dbfd492afd3d79b0954fcf4477236f5c6c4830/data/scenario/scene1.ks) 对照正文和选项。补充用例见[官方样本](https://tyrano.jp/sample/)。 |

首版验收范围：

| 能力 | Ren’Py | TyranoScript |
| --- | --- | --- |
| 对白与推进 | 引号内正文、静态说话人、绑定到下一句的显式配音。区分字面转义、插值和文本标记。 | 正文与说话人、`[l]` / `[p]` 形成的推进点、明确绑定的音频。按显示段落合并正文和行内标签。 |
| 静态流程 | 统一解析跨文件 label、显式 jump/call/return 和普通 menu。保留标签间自然顺序、分支汇合和调用返回点。 | 以文件和标签组成目标，解析 `[jump]`、`[call]`、`[return]` 和普通 `[glink]` + `[s]`。保留跨文件返回位置。 |
| 基础画面与音频 | 静态 scene/show/hide、音乐、音效和定时等待。按所支持的图层处理 `scene` 清场。 | 静态 bg/chara_show/chara_mod/chara_hide、音乐、音效和定时等待。显式区分毫秒、等待结束、自动站位和淡化参数。 |
| 需要先确认语义 | Ren’Py 的 menu 在所有选项隐藏时会继续执行，Eiyashou 原生 choice 此时会报错。同一用例应同时检查直读和迁移，不能直接生成一个空 choice。 | 固定样本的 `first.ks` 先调用初始化脚本，再跳到自定义标题。测试直读时由 Kēne 清单指定剧情入口。动态标签目标、自动配音编号和后续页面的等待条件单独核对。 |

先处理静态文字、资源和控制流。条件只接受能明确表达成 Kēne 类型和运算的子集，
对无法确定的跳转、Python、`[iscript]`、复杂 ATL、自定义菜单或插件给出带位置的诊断。
输入以源码为范围：Ren’Py `.rpyc` / `.rpa`、已导出的 Tyrano 成品和原引擎旧存档不在首批范围。
[Ren’Py Python](https://www.renpy.org/doc/html/python.html)、
[Screen](https://www.renpy.org/doc/html/screens.html)和[ATL](https://www.renpy.org/doc/html/transforms.html)
用于识别这些边界。官方 [`dialogue.tab` 导出](https://www.renpy.org/doc/html/cli.html#dialogue)
可作为独立的对白导入来源，表格不含可执行的章节和演出流程。

仓库回归使用自制最小剧本和已有测试媒体，覆盖线性播放、跨文件调用、选项执行后汇合、配音绑定
与不可转换的输入。外部样本留在本机作行为对照。每种格式用同一组场景验收直读和 `migrate`，
核对对白顺序、路线、等待与资源引用，再验证编译后的发行包。直读可表达而 `.shou`
仍不能表示的动作，由 `migrate` 在源位置报错。

### ONScripter / Ponscripter 与吉里吉里 KAG3

两个方向都先读明文剧本，由作者在 Kēne 工程清单中登记素材和剧情入口。
ONScripter 的 `.txt` 与 WebGAL 同扩展名，KAG3 的 `.ks` 与 TyranoScript 同扩展名，
均由工程显式选择适配器及方言，不按扩展名猜测语义。

| 资料 | ONScripter / Ponscripter | 吉里吉里 KAG3 |
| --- | --- | --- |
| 格式与上游 | [NScripter 官方手册入口](https://nscripter.com/nscripter/)、[ONScripter 项目说明](https://ogapee.github.io/www/onscripter_en.html)。以 [ONScripter 固定源码 848a608](https://github.com/ogapee/onscripter/tree/848a60892e4d721459e8d1051e1b8fe45164c3e9) 对照 `0.txt` / `00.txt`，以 [Ponscripter 固定源码 ba457e4](https://github.com/07th-mod/ponscripter-fork/tree/ba457e4261f9876a707d12ee03fd22dc6b0a2478) 对照 UTF-8 `0.utf`。 | [KAG3 标签手册](https://krkrz.github.io/krkr2doc/kag3doc/contents/Tags.html)、[KAG 与 TJS 的边界](https://krkrz.github.io/krkr2doc/kag3doc/contents/TJSTips.html)。以[吉里吉里 Z 的 KAG3 源码 1f3ab30](https://github.com/krkrz/kag3/tree/1f3ab309106d210e3169bbbe0fb4e066ae463b42)为对照。 |
| 解析与行为 | [ONScripter ScriptHandler](https://github.com/ogapee/onscripter/blob/848a60892e4d721459e8d1051e1b8fe45164c3e9/ScriptHandler.cpp) 查明文入口、分行和点击标记，[命令实现](https://github.com/ogapee/onscripter/blob/848a60892e4d721459e8d1051e1b8fe45164c3e9/ONScripter_command.cpp) 查控制流和演出，[Ponscripter ScriptHandler](https://github.com/07th-mod/ponscripter-fork/blob/ba457e4261f9876a707d12ee03fd22dc6b0a2478/src/ScriptHandler.cpp) 查文件名与编码差异。 | [KAGParser 源码](https://github.com/krkrz/KAGParser/blob/c2269b26b390bd09aa1f2b39d7d779cb79c26f2e/KAGParser.cpp) 查标签、跳转栈和宏的语法。源码的 [first.ks](https://github.com/krkrz/kag3/blob/1f3ab309106d210e3169bbbe0fb4e066ae463b42/data/scenario/first.ks) 可核对基本文本入口与带标题的 label。 |
| 首版范围 | 普通正文与推进标记、静态 `goto/gosub/return`、简单 `select`、`bg/lsp/csp` 与已映射的 BGM、音效、语音。先验收 UTF-8 样本，日文 CP932 输入按所选方言单独验证解码，不用替换字符掩盖失败。 | 正文、`[l]` / `[p]`、跨文件 `[jump]` / `[call]` / `[return]`、指向静态标签的 `[link]` / `[endlink]` + `[s]`、已映射的前页图层、BGM 和音效。 |
| 需单独处理 | `textgosub` 可接管对白推进，`btnwait` 可把图形按键结果写入变量，带自定义上屏效果的语句也需逐项核对。《水仙 Side 2nd》的本机 `0.utf` 到 `.shou` 移植可作对照，已有缺素材和转场近似须与原作区分。 | `page=back`、`[trans]`、`[wt]` 涉及背页、过渡与等待，不能按普通换图处理。宏、`cond/exp`、动态属性和自定义图形链接超出基础子集时，报告原文件与行号。 |

封装剧本 `nscript.dat` / `pscript.dat`、NSA/SAR/NS2 与 XP3 素材档案、TJS/KAGEX、
各分支专用插件和旧存档不纳入首版。KAG3 只接剧情语法，不执行 TJS。回归样本应验证两种 `.ks`
在相同标签写法下各走对应适配器，并验证 ONS 的正文/点击和跨片段调用不会多推进或跳过台词。
