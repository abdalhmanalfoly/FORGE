# FORGE MINI

**FORGE MINI** هو Runtime صغير ومكتوب بـ Rust وظيفته تنفيذ "أدوات" (Tools) لصالح وكلاء الذكاء الاصطناعي بشكل منظم وآمن نسبيًا.

الفكرة الأساسية: بدل ما الـ Agent ينفذ أوامر/أكواد مباشرة وبشكل فوضوي، يرسل مهمة (Task) بصيغة JSON، والـ runtime يقوم بـ:
- قراءة المهمة والتحقق منها (Validation)
- التأكد من وجود الأدوات المطلوبة
- فحص الصلاحيات (Permissions) قبل التنفيذ
- جدولة العمليات (Sequential أو Concurrent)
- تنفيذ الأدوات مع عزل الأخطاء والـ timeout والإلغاء
- إرجاع تقرير تنفيذ منظم (Execution Report) بصيغة JSON/نص

> **مهم:** هذا المشروع لا يحتوي على LLM. هو طبقة تنفيذ/أدوات فقط (Tool Execution Runtime). كما أنه **ليس Sandbox آمن للإنتاج**، بل مشروع تعليمي/أساس هندسي جيد (learning-grade). راجع `docs/SECURITY.md`.

---

## ماذا يقدّم المشروع؟

- Workspace بـ Cargo مكوّن من 4 crates منفصلة بوضوح.
- Rust Edition 2024 و `unsafe_code = "forbid"` (لا يوجد unsafe).
- نظام Tools قابل للتوسعة:
  - تكتب الأداة كـ `TypedTool` (مدخل/مخرج مُعرّف بالأنواع)
  - وتحصل تلقائيًا على تنفيذ ديناميكي `Tool` عبر blanket impl.
- 4 أدوات مدمجة:
  - `calculator`
  - `list_files`
  - `read_file`
  - `shell` (مقيّد جدًا)
- نظام صلاحيات (`filesystem_read`, `filesystem_write`, `shell_execution`) مع افتراضي آمن: **قراءة فقط**.
- عزل مسارات الملفات داخل Workspace فقط + رفض `..` والمسارات الخارجة والـ symlinks.
- Scheduler غير متزامن (Tokio) مع:
  - حد أقصى للتوازي (bounded concurrency)
  - timeout للمهمة كاملة
  - إلغاء تعاوني (Ctrl-C / CancellationToken)
  - عزل panic حتى لا يسقط الـ runtime
- آلة حالات للمهمة (Task State Machine): `pending → running → completed|failed|cancelled`
- CLI باسم `forge` يدعم إخراج نصي و JSON + logging عبر `tracing`.
- توثيق معماري وأمني وتعليمي داخل `docs/`.

---

## هيكل المشروع (Workspace)

```text
.
├── Cargo.toml                  # Workspace manifest
├── Cargo.lock
├── README.md
├── docs/
│   ├── ARCHITECTURE.md         # المعمارية وتدفق التنفيذ
│   ├── SECURITY.md             # نموذج التهديد والقيود الأمنية
│   └── LEARNING_GUIDE.md       # شرح مفاهيم Rust المستخدمة في المشروع
├── examples/
│   ├── sample_task.json        # مثال مهمة (concurrent)
│   └── shell_task.json         # مثال مهمة shell (تحتاج صلاحية + allowlist)
└── crates/
    ├── forge-core/             # الأنواع الأساسية (بدون I/O)
    ├── forge-tools/            # الأدوات المدمجة
    ├── forge-runtime/          # المحرك/الـ scheduler/registry/executor
    └── forge-cli/              # واجهة سطر الأوامر `forge`
```

### مسؤولية كل Crate

| Crate | الدور |
|---|---|
| `forge-core` | يعرّف "لغة" المشروع: Task/Operation/Status/Mode، Tool traits، Results/Report، Errors، Permissions. لا I/O ولا async runtime. |
| `forge-tools` | تنفيذ الأدوات الفعلية (calculator/filesystem/shell). يعرف `forge-core` فقط ولا يعرف الـ engine. |
| `forge-runtime` | تسجيل الأدوات وتشغيلها: `ToolRegistry` + `executor` + `Scheduler` + `ForgeEngine`. يعرف `forge-core` فقط (و `forge-tools` فقط في الاختبارات). |
| `forge-cli` | نقطة التجميع (composition root): يقرأ CLI args، يبني الـ engine، يسجل الأدوات، يشغل المهمة، ويطبع النتيجة. |

هذا الفصل مهم لأنه يجعل إضافة أداة جديدة ممكنة بدون تعديل المحرك.

---

## المعمارية وتدفق التنفيذ

```mermaid
flowchart LR
    CLI["forge-cli<br/>(clap, output)"] -->|Task JSON| ENG
    subgraph RT["forge-runtime"]
        ENG["ForgeEngine<br/>validate / run / report"]
        REG["ToolRegistry<br/>name → Arc&lt;dyn Tool&gt;"]
        SCH["Scheduler<br/>JoinSet + deadline + cancel"]
        EXE["executor::execute_one<br/>permission re-check + timing"]
        ENG --> REG
        ENG --> SCH --> EXE
    end
    subgraph CORE["forge-core"]
        T["Task / Operation / TaskStatus"]
        TR["Tool + TypedTool traits"]
        R["ToolResult / ExecutionReport"]
        P["Permission / PermissionSet"]
    end
    subgraph TOOLS["forge-tools"]
        C["calculator"]
        F["list_files / read_file<br/>(Workspace sandbox)"]
        S["shell<br/>(allowlist, no shell)"]
    end
    CLI -.registers.-> TOOLS
    TOOLS --> CORE
    RT --> CORE
    EXE --> TR
```

### ماذا يحدث عند تشغيل `forge run task.json`؟

1. **CLI** يقرأ ملف JSON ويحوّله إلى `Task` (`Task::from_json`).
2. يتم تطبيع العملية (Normalization): أي عملية بدون `id` تحصل على `op-1`, `op-2`...
3. **CLI** يبني `ForgeEngine`:
   - يفتح الـ workspace (canonicalize)
   - يجهّز `ShellPolicy` (deny by default + allow prefixes من args)
   - يحدد الصلاحيات الممنوحة
   - يسجل الأدوات في `ToolRegistry`
4. **Engine** ينفذ `run_with_cancel`:
   - يتحقق أن المهمة `Pending`
   - يعمل pre-flight validation
   - إن وجدت مشاكل: يرفض المهمة كلها ويرجع `Rejected` ولا ينفذ أي عملية
   - إن كانت سليمة: يحوّل الحالة إلى `Running`
   - يجهّز Jobs (tool + input + operation_id)
   - يمررها للـ `Scheduler`
5. **Scheduler** يشغّل العمليات حسب الوضع:
   - `sequential`: عملية واحدة في كل مرة + fail-fast
   - `concurrent`: حتى `max_concurrency` عمليات بالتوازي + يكمل الباقي حتى لو فشلت عملية
6. كل عملية تُنفذ عبر `executor::execute_one`:
   - إعادة فحص الصلاحيات (defence in depth)
   - قياس الزمن
   - تنفيذ الأداة
   - تحويل الخطأ إلى `ToolResult` (بدون إسقاط باقي النتائج)
7. **Engine** يحدد الحالة النهائية ويُنشئ `ExecutionReport`.

### آلة حالات المهمة (Task State Machine)

```text
Pending ──► Running ──► Completed
   │           ├──────► Failed
   │           └──────► Cancelled
   ├──► Failed      (رفض قبل التنفيذ / validation)
   └──► Cancelled
```

الانتقالات القانونية معرفة في مكان واحد فقط: `TaskStatus::can_transition_to`، والتنفيذ الفعلي عبر `Task::transition`.

---

## نموذج المهمة (Task JSON)

مثال (من `examples/sample_task.json`):

```json
{
  "name": "inspect-project",
  "description": "List the workspace, run a calculation and read the README as three independent operations.",
  "mode": "concurrent",
  "timeout_ms": 10000,
  "operations": [
    { "id": "list-workspace", "tool": "list_files", "input": { "path": "." } },
    { "id": "multiply", "tool": "calculator", "input": { "operation": "multiply", "a": 10, "b": 5 } },
    { "id": "read-readme", "tool": "read_file", "input": { "path": "README.md" } }
  ]
}
```

### الحقول

- `name` (مطلوب): اسم المهمة.
- `description` (اختياري): وصف حر.
- `mode` (اختياري): `sequential` (الافتراضي) أو `concurrent`.
- `timeout_ms` (اختياري): مهلة المهمة كاملة بالملي ثانية (الافتراضي 30000، الحد الأقصى 3,600,000).
- `operations` (مطلوب): قائمة العمليات.

### حقول العملية (Operation)

- `id` (اختياري): معرف فريد داخل المهمة. إن لم يُكتب يُولَّد تلقائيًا (`op-1`, ...).
- `tool` (مطلوب): اسم الأداة المسجلة.
- `input` (اختياري): JSON خاص بالأداة (إن غاب يُعامل كـ `null`، وبعض الأدوات تقبل ذلك حسب schema).

### قواعد مهمة في التحقق (Validation)

- أسماء/هياكل غير معروفة في JSON مرفوضة (`deny_unknown_fields`) — هذا مفيد لاكتشاف الأخطاء الإملائية.
- المهمة يجب أن تحتوي عملية واحدة على الأقل.
- حد أقصى 1000 عملية لكل مهمة.
- `timeout_ms` يجب أن يكون بين 1 و 3,600,000.
- IDs العمليات يجب أن تكون فريدة وغير فارغة.
- يتم التحقق من:
  - الأداة موجودة؟
  - الصلاحيات ممنوحة؟
  - input الأداة صحيح حسب schema + check() الخاصة بالأداة؟

إذا فشل validation: **لا يتم تنفيذ أي عملية**.

---

## الأدوات المدمجة (Built-in Tools)

| الأداة | الصلاحيات المطلوبة | الوصف | ملاحظات |
|---|---|---|---|
| `calculator` | لا شيء | عمليات حسابية بسيطة | تدعم `add/subtract/multiply/divide` (وتقبل أسماء طويلة مثل `addition`...) وترفض القسمة على صفر ونتائج غير منتهية (inf/NaN). |
| `list_files` | `filesystem_read` | عرض محتويات مجلد داخل الـ workspace | تُرجع `name/kind/size_bytes/modified_unix_secs` مرتبة بالاسم. لا تتبع symlinks. حد أقصى 10,000 عنصر. |
| `read_file` | `filesystem_read` | قراءة ملف UTF-8 داخل الـ workspace | حد افتراضي 1 MiB وحد أقصى 16 MiB. يرفض الملفات غير UTF-8 والملفات الكبيرة. |
| `shell` | `shell_execution` | تشغيل أمر من allowlist بدون shell | ينفذ البرنامج كـ `program + args` مباشرة (لا `sh -c`)، يمرر env محدود، يحدد timeout، ويحد حجم stdout/stderr. exit code غير الصفري يُعاد كبيانات وليس خطأ tool. |

### ملاحظات مهمة عن أداة `shell`

- **مقفلة افتراضيًا**: بدون `--allow-command` لن يُسمح بأي أمر.
- المطابقة تتم على **بادئة tokens** (prefix tokens):
  - السماح بـ `cargo test` يسمح بـ `cargo test --workspace`
  - لكنه لا يسمح بـ `cargo install ...`
- لا يوجد quoting؛ التقسيم بالمسافات فقط.
- لا يوجد shell parsing، لذلك `; | && $()` لا تُفسَّر كبنية shell (لكنها تبقى نصًا حرفيًا في args).
- هذا ليس sandbox: الأمر المسموح قد ينفذ أي شيء ضمن صلاحيات المستخدم.

---

## الصلاحيات (Permissions)

الصلاحيات المتاحة:
- `filesystem_read` (ممنوحة افتراضيًا)
- `filesystem_write` (معرّفة لكن لا توجد أداة مدمجة تستخدمها الآن)
- `shell_execution`

خصائص مهمة:
- الصلاحيات تُمنح من الـ CLI فقط (`--grant ...`)، وليس من ملف المهمة.
- يتم الفحص مرتين:
  1. قبل التنفيذ في `ForgeEngine::validate` (رفض المهمة كاملة)
  2. قبل تنفيذ كل عملية في `executor::execute_one` (دفاع إضافي)

---

## واجهة سطر الأوامر (CLI)

الباينري اسمه `forge` (crate: `forge-cli`).

### الأوامر

- `forge tools` — عرض الأدوات المسجلة والصلاحيات المطلوبة
- `forge run <task.json>` — تنفيذ مهمة
- `forge inspect <task.json>` — التحقق من المهمة بدون تنفيذ
- `forge version` — عرض الإصدار

### أهم الخيارات (Global Options)

- `--workspace <DIR>`: جذر مساحة العمل (افتراضي `.`)
- `--grant <PERMISSION>`: منح صلاحية (يمكن تكرارها)
- `--allow-command "<PREFIX>"`: السماح ببادئة أمر shell (يمكن تكرارها)
- `--max-concurrency <N>`: حد التوازي في وضع `concurrent` (افتراضي 4، من 1 إلى 256)
- `--format text|json`: صيغة الإخراج
- `-v / -vv / -vvv`: زيادة مستوى اللوج على stderr (`RUST_LOG` يملك الأولوية)

### أكواد الخروج (Exit Codes)

- `0`: نجاح (أو inspect صالح)
- `1`: المهمة فشلت / رُفضت / غير صالحة
- `2`: خطأ استخدام/قراءة ملف/JSON/مشاكل CLI نفسها

### أمثلة استخدام

```bash
# عرض الأدوات
forge tools

# التحقق من مهمة بدون تنفيذ
forge inspect examples/sample_task.json

# تشغيل مهمة
forge run examples/sample_task.json

# تشغيل مع إخراج JSON
forge run examples/sample_task.json --format json

# تشغيل مثال shell (يحتاج صلاحية + allowlist)
forge --grant shell_execution --allow-command "cargo --version" run examples/shell_task.json
```

> أثناء التطوير داخل المستودع عادةً ستستخدم:
> `cargo run -p forge-cli -- <args>`

---

## شكل المخرجات (Reports)

### تقرير التنفيذ (`ExecutionReport`)
يحتوي على:
- `task_id`, `task_name`, `status`, `mode`, `max_concurrency`
- `total_duration_ms`
- `results[]` (لكل عملية: `operation_id`, `tool`, `success`, `duration_ms`, `output`, `error?`)
- `summary` (`total/succeeded/failed`)
- `error` على مستوى المهمة (مثل timeout/cancelled)

### سلوك مهم
- فشل أداة لا يعني إسقاط التقرير بالكامل؛ يتم تسجيله كـ `ToolResult` فاشل.
- في `sequential` يتم التوقف عند أول فشل وتُعلّم العمليات التالية كـ "skipped".
- في `concurrent` تُنفذ كل العمليات (حتى لو فشلت بعضُها).

---

## الأمان والقيود (ملخص عملي)

هذا المشروع يطبّق عادات جيدة (least privilege, deny by default, bounded resources) لكنه **ليس sandbox**.

### ما الذي يتم حمايته جيدًا (ضمن نطاق المشروع)
- رفض الأدوات غير المصرح بها قبل التنفيذ.
- حصر ملفات `list_files/read_file` داخل workspace.
- رفض traversal (`..`) والمسارات المطلقة الخارجة.
- رفض symlinks في مسار أدوات الملفات.
- shell بدون مترجم أوامر + allowlist + env محدود + timeout + حد لحجم المخرجات.

### قيود معروفة (مهمة)
- allowlist للأمر لا تمنع الأمر المسموح من فعل أشياء خطيرة (مثل `cargo test` الذي قد يشغل كود من المشروع).
- فحص المسارات ليس ذريًا بالكامل (TOCTOU ممكن نظريًا).
- لا توجد حدود CPU/Memory/Process-count حقيقية.
- عند timeout يتم قتل العملية المباشرة، لكن الأحفاد (grandchildren) ليسوا مضمونَي القتل.
- قيود المسارات تطبق على أدوات filesystem فقط، وليس على ما قد يفعله أمر shell مسموح به.

التفاصيل الكاملة في: `docs/SECURITY.md`

---

## التوسعة: إضافة Tool جديدة

إضافة أداة جديدة لا تتطلب تعديل المحرك، فقط:

1. أنشئ نوعًا جديدًا للأداة.
2. نفّذ `TypedTool`:
   - `NAME`, `DESCRIPTION`, `PERMISSIONS`
   - `Input`, `Output`
   - `run(...)`
   - (اختياري) `check(...)` للتحقق الإضافي
3. سجّلها في CLI داخل `build_engine` (أو في أي مكان يبني الـ registry).

مثال مرجعي بسيط: `crates/forge-tools/src/calculator.rs`

### لماذا هذا التصميم جيد؟
- الـ runtime يتعامل مع `dyn Tool` فقط.
- تحويل `TypedTool -> Tool` يتم تلقائيًا (blanket impl) مع:
  - parsing للـ JSON
  - validation
  - serialization للمخرجات
  - توحيد الأخطاء

---

## الاختبارات والجودة (حسب توثيق المشروع)

المشروع يحتوي على اختبارات وحدة/تكامل داخل الـ crates (وليس مجلد tests في الجذر لأن الـ workspace virtual).

أوامر التحقق القياسية:

```bash
cargo fmt --all --check
cargo check --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

README الأصلي للمشروع يوثّق نتيجة تشغيل سابقة في بيئة التطوير:
- **99 اختبار ناجح / 0 فشل**
- Clippy بدون warnings (مع `-D warnings`)

> لم يتم تشغيل هذه الأوامر في هذه الجلسة (بطلبك: فهم المشروع فقط بدون تشغيل).

---

## الأداء (ملخص من قياسات موثقة في المشروع)

يوجد benchmark للـ scheduler في `crates/forge-runtime/benches/scheduling.rs` (ومذكور في README).

النتائج الموثقة تُظهر:
- في workloads تعتمد على I/O/wait، التوازي يعطي تسريعًا واضحًا تقريبًا حسب الحد.
- overhead المحرك صغير جدًا (حوالي ميكروثانية لكل عملية في قياس no-op).
- القياسات كانت على بيئة 1 vCPU لذلك لا تمثل تسريع CPU-bound الحقيقي.

---

## خارطة طريق مستقبلية (Roadmap)

أفكار التوسع المذكورة في المشروع:
- أداة `write_file` (الصلاحية موجودة بالفعل)
- timeouts/retries لكل عملية + DAG dependencies (`depends_on`)
- عزل أقوى للـ shell (process groups, rlimits, namespaces/seccomp, containers/WASM)
- وصول ملفات أكثر أمانًا ذريًا (openat/O_NOFOLLOW)
- واجهة LLM أمامية تحول طلبات اللغة الطبيعية إلى Task JSON
- streaming progress events و daemon mode
- حفظ تاريخ المهام وسجلات تدقيق منظمة

---

## ملفات تستحق القراءة لفهم سريع

- `crates/forge-core/src/task.rs` — نموذج المهمة + state machine
- `crates/forge-core/src/tool.rs` — تصميم `Tool` / `TypedTool`
- `crates/forge-runtime/src/engine.rs` — منطق التحقق والتنفيذ وبناء التقرير
- `crates/forge-runtime/src/scheduler.rs` — التوازي، الإلغاء، timeout، fail-fast
- `crates/forge-tools/src/filesystem.rs` — منطق الـ workspace sandbox
- `crates/forge-tools/src/shell.rs` — سياسة تنفيذ الأوامر والقيود
- `crates/forge-cli/src/commands.rs` — ربط كل شيء ببعضه (composition root)
- `docs/ARCHITECTURE.md` و `docs/SECURITY.md` — التوثيق المعماري والأمني

---

## الخلاصة

FORGE MINI مشروع ممتاز لفهم كيفية بناء **Agent Tool Runtime** بطريقة هندسية نظيفة في Rust:
- فصل مسؤوليات واضح بين الأنواع/الأدوات/المحرك/الـ CLI
- تصميم أدوات قابل للتوسعة
- نموذج تنفيذ آمن نسبيًا افتراضيًا (deny by default)
- تقارير منظمة وأخطاء قابلة للتفسير
- قاعدة جيدة يمكن البناء عليها لاحقًا لإضافة LLM planner أو عزل أقوى أو أدوات أكثر.
