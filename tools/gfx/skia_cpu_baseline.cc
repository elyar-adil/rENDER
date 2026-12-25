// rENDER synthetic primitive comparison against unmodified native Skia.
// Input files are exported from the same Rust benchmark, never captured pages.
// No PNG, snapshot, GPU, image encoding or filesystem IO is included in timing.
#include "include/core/SkCanvas.h"
#include "include/core/SkColor.h"
#include "include/core/SkColorSpace.h"
#include "include/core/SkImageInfo.h"
#include "include/core/SkPaint.h"
#include "include/core/SkRect.h"
#include "include/core/SkSurface.h"

#include <algorithm>
#include <array>
#include <chrono>
#include <cstdint>
#include <cstdlib>
#include <filesystem>
#include <fstream>
#include <iostream>
#include <memory>
#include <optional>
#include <string>
#include <utility>
#include <vector>

namespace {
using Clock = std::chrono::steady_clock;
using Bytes = std::vector<uint8_t>;
constexpr size_t kWarmup = 3, kSamples = 21;

void require(bool ok, const char* what) {
    if (!ok) {
        std::cerr << "SKIA_NATIVE_CPU_BASELINE_FAIL " << what << "\n";
        std::exit(1);
    }
}
struct Bounds {
    uint32_t l, t, r, b;
    bool operator==(const Bounds&) const = default;
};
struct Command {
    Bounds bounds;
    std::array<uint8_t, 4> rgba;
    bool operator==(const Command&) const = default;
};
struct Scene {
    uint32_t width, height;
    std::vector<Command> commands;
    size_t bytes() const { return size_t(width) * height * 4; }
};
struct Frame {
    Bytes pixels;
    sk_sp<SkSurface> surface;
    explicit Frame(const Scene& scene, const Bytes* previous = nullptr)
        : pixels(previous ? *previous : Bytes(scene.bytes())) {
        require(pixels.size() == scene.bytes(), "invalid surface byte length");
        const SkImageInfo info = SkImageInfo::Make(
            int(scene.width), int(scene.height), kRGBA_8888_SkColorType,
            kPremul_SkAlphaType, nullptr);
        surface = SkSurfaces::WrapPixels(info, pixels.data(), size_t(scene.width) * 4);
        require(bool(surface), "Skia direct raster surface creation failed");
    }
    Frame(const Frame&) = delete;
    Frame& operator=(const Frame&) = delete;
};

Scene load_scene(const std::filesystem::path& path) {
    std::ifstream in(path);
    std::string magic;
    Scene scene{};
    uint32_t count = 0;
    require(bool(in >> magic >> scene.width >> scene.height >> count), "manifest header");
    require(magic == "RGBA_RECT_V1" && scene.width > 0 && scene.width <= 1280 &&
            scene.height > 0 && scene.height <= 720 && count <= 256, "manifest limits");
    for (uint32_t i = 0; i < count; ++i) {
        Command cmd{};
        uint32_t r, g, b, a;
        require(bool(in >> cmd.bounds.l >> cmd.bounds.t >> cmd.bounds.r >> cmd.bounds.b
                    >> r >> g >> b >> a), "manifest command");
        require(cmd.bounds.l < cmd.bounds.r && cmd.bounds.t < cmd.bounds.b &&
                cmd.bounds.r <= 4096 && cmd.bounds.b <= 4096 &&
                r <= 255 && g <= 255 && b <= 255 && a <= 255, "invalid rectangle");
        cmd.rgba = {uint8_t(r), uint8_t(g), uint8_t(b), uint8_t(a)};
        scene.commands.push_back(cmd);
    }
    require(!(in >> magic), "unexpected trailing command");
    return scene;
}
Bytes load_reference(const std::filesystem::path& path, size_t expected) {
    require(std::filesystem::file_size(path) == expected, "reference size");
    Bytes data(expected);
    std::ifstream in(path, std::ios::binary);
    require(bool(in.read(reinterpret_cast<char*>(data.data()), std::streamsize(expected))),
            "reference read");
    return data;
}
SkRect skrect(const Bounds& r) {
    return SkRect::MakeLTRB(float(r.l), float(r.t), float(r.r), float(r.b));
}
Bounds unite(const Bounds& a, const Bounds& b) {
    return {std::min(a.l,b.l), std::min(a.t,b.t), std::max(a.r,b.r), std::max(a.b,b.b)};
}
std::optional<Bounds> damage(const Scene& old, const Scene& now) {
    require(old.width == now.width && old.height == now.height, "incompatible retained size");
    size_t first = 0;
    const auto& a = old.commands;
    const auto& b = now.commands;
    while (first < a.size() && first < b.size() && a[first] == b[first]) ++first;
    size_t end_a = a.size(), end_b = b.size();
    while (end_a > first && end_b > first && a[end_a-1] == b[end_b-1]) {
        --end_a; --end_b;
    }
    std::optional<Bounds> result;
    auto add = [&](const Command& cmd) {
        result = result ? unite(*result, cmd.bounds) : cmd.bounds;
    };
    for (size_t i = first; i < end_a; ++i) add(a[i]);
    for (size_t i = first; i < end_b; ++i) add(b[i]);
    if (!result) return std::nullopt;
    result->l = std::min(result->l, now.width);
    result->r = std::min(result->r, now.width);
    result->t = std::min(result->t, now.height);
    result->b = std::min(result->b, now.height);
    if (result->l == result->r || result->t == result->b) return std::nullopt;
    return result;
}
void paint(Frame& frame, const Scene& scene, std::optional<Bounds> repair) {
    SkCanvas* canvas = frame.surface->getCanvas();
    if (repair) {
        canvas->save();
        canvas->clipRect(skrect(*repair), SkClipOp::kIntersect, false);
    }
    canvas->drawColor(SK_ColorWHITE, SkBlendMode::kSrc);
    SkPaint paint;
    paint.setAntiAlias(false);
    paint.setDither(false);
    paint.setStyle(SkPaint::kFill_Style);
    paint.setBlendMode(SkBlendMode::kSrcOver);
    for (const Command& cmd : scene.commands) {
        if (repair && (cmd.bounds.r <= repair->l || cmd.bounds.l >= repair->r ||
                       cmd.bounds.b <= repair->t || cmd.bounds.t >= repair->b)) continue;
        paint.setARGB(cmd.rgba[3], cmd.rgba[0], cmd.rgba[1], cmd.rgba[2]);
        canvas->drawRect(skrect(cmd.bounds), paint);
    }
    if (repair) canvas->restore();
}
std::unique_ptr<Frame> full(const Scene& scene) {
    auto frame = std::make_unique<Frame>(scene);
    paint(*frame, scene, std::nullopt);
    return frame;
}
void step_dirty(Frame& frame, const Scene& previous, const Scene& current) {
    auto rect = damage(previous, current);
    require(rect.has_value(), "benchmark expects one changed overlay");
    require((rect->r - rect->l) * (rect->b - rect->t) == 480, "unexpected repair area");
    paint(frame, current, rect);
}
void pixel_report(const std::string& name, const char* state, const Bytes& native,
                  const Bytes& reference, bool opaque) {
    require(native.size() == reference.size(), "pixel count");
    uint64_t different_pixels = 0, different_channels = 0, abs_total = 0;
    unsigned maximum = 0;
    for (size_t i = 0; i < native.size(); i += 4) {
        require(native[i+3] == 255 && reference[i+3] == 255, "opaque destination lost");
        bool changed = false;
        for (size_t c = 0; c < 4; ++c) {
            unsigned delta = unsigned(std::abs(int(native[i+c]) - int(reference[i+c])));
            maximum = std::max(maximum, delta);
            abs_total += delta;
            different_channels += delta != 0;
            changed |= delta != 0;
        }
        different_pixels += changed;
    }
    std::cout << "SKIA_PIXEL_DIFF fixture=" << name << " state=" << state
              << " pixels=" << native.size()/4 << " different_pixels=" << different_pixels
              << " different_channels=" << different_channels << " max_abs_channel=" << maximum
              << " abs_total=" << abs_total
              << " exact=" << (different_channels == 0 ? "true" : "false") << "\n";
    // The opaque control is an exact gate. For translucent sources, Skia's
    // native premultiplied rounding may differ; report it, never claim identical
    // output or modify native Skia to imitate the independent CPU oracle.
    if (opaque) require(different_channels == 0, "opaque comparator pixel mismatch");
}
uint64_t elapsed(Clock::time_point start) {
    return uint64_t(std::chrono::duration_cast<std::chrono::nanoseconds>(
        Clock::now() - start).count());
}
void summarize(const std::string& name, const char* path, const std::vector<uint64_t>& ns) {
    require(ns.size() == kSamples, "sample count");
    auto sorted = ns;
    std::sort(sorted.begin(), sorted.end());
    std::cout << "SKIA_CPU_BASELINE fixture=" << name << " path=" << path
              << " samples=" << ns.size() << " median_ns=" << sorted[ns.size()/2]
              << " p95_ns=" << sorted[(ns.size()*95+99)/100-1] << "\n";
    for (size_t i = 0; i < ns.size(); ++i)
        std::cout << "SKIA_CPU_SAMPLE fixture=" << name << " path=" << path
                  << " index=" << i << " ns=" << ns[i] << "\n";
}
void benchmark(const std::filesystem::path& root, const std::string& name, bool opaque) {
    const Scene a = load_scene(root/(name+"-a.scene"));
    const Scene b = load_scene(root/(name+"-b.scene"));
    require(a.width == b.width && a.height == b.height, "fixture dimensions");
    if (opaque) {
        for (const Scene* s : {&a, &b}) for (const auto& cmd : s->commands)
            require(cmd.rgba[3] == 255, "nonopaque opaque-subset command");
    }
    const Bytes ra = load_reference(root/(name+"-a.rgba"), a.bytes());
    const Bytes rb = load_reference(root/(name+"-b.rgba"), b.bytes());
    auto own_a = full(a);
    auto own_b = full(b);
    require(own_a->pixels != own_b->pixels, "changes must affect native output");
    pixel_report(name, "a", own_a->pixels, ra, opaque);
    pixel_report(name, "b", own_b->pixels, rb, opaque);

    auto retained_copy = full(a);
    auto retained_inplace = full(a);
    auto previous = &a;
    const std::array<const char*, 3> labels = {"full", "retained_owned", "retained_inplace"};
    std::array<std::vector<uint64_t>, 3> timings;
    for (size_t iteration = 0; iteration < kWarmup + kSamples; ++iteration) {
        const Scene& current = iteration % 2 == 0 ? b : a;
        const Bytes& expected = iteration % 2 == 0 ? own_b->pixels : own_a->pixels;
        for (size_t offset = 0; offset < labels.size(); ++offset) {
            const size_t path = (iteration + offset) % labels.size();
            auto start = Clock::now();
            uint64_t ns = 0;
            if (path == 0) {
                auto frame = full(current);  // allocation/wrap/paint included
                ns = elapsed(start);
                require(frame->pixels == expected, "native full output changed");
            } else if (path == 1) {
                auto frame = std::make_unique<Frame>(current, &retained_copy->pixels);
                step_dirty(*frame, *previous, current); // copy/clip/replay included
                ns = elapsed(start);
                retained_copy = std::move(frame);
                require(retained_copy->pixels == expected, "native copied dirty differed");
            } else {
                step_dirty(*retained_inplace, *previous, current);
                ns = elapsed(start);
                require(retained_inplace->pixels == expected, "native in-place dirty differed");
            }
            if (iteration >= kWarmup) timings[path].push_back(ns);
        }
        previous = &current;
    }
    for (size_t i = 0; i < labels.size(); ++i) summarize(name, labels[i], timings[i]);
}
}
int main(int argc, char** argv) {
    require(argc == 3, "usage: skia_cpu_baseline ABSOLUTE_FIXTURE_DIRECTORY FIXTURE");
    const std::filesystem::path root(argv[1]);
    require(root.is_absolute() && std::filesystem::is_directory(root), "fixture directory");
    const std::string selected(argv[2]);
    bool found = false;
    for (const char* case_name : {"sparse", "overlap"}) {
        for (const char* dimensions : {"640x360", "1280x720"}) {
            const std::string stem = std::string(case_name) + "-" + dimensions;
            if (selected == stem+"-alpha") {
                benchmark(root, selected, false);
                found = true;
            } else if (selected == stem+"-opaque") {
                benchmark(root, selected, true);
                found = true;
            }
        }
    }
    require(found, "unknown fixed fixture");
    std::cout << "SKIA_NATIVE_CPU_BASELINE_PASS fixture=" << selected
              << " three paths, 21 samples each; native full/dirty parity and independent RGBA differences\n";
    return 0;
}
