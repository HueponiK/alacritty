#include <QApplication>
#include <QImage>
#include <QPainter>
#include <QStyle>
#include <QStyleOptionSlider>
#include <QTabBar>
#include <QToolButton>

#include <algorithm>
#include <cmath>
#include <cstdint>
#include <memory>

namespace {

// Qt borrows argv for the application's entire lifetime. Pass the QPA options
// here rather than changing the environment inherited by terminal processes.
struct Application {
    int argc = 5;
    char args[5][16] = {"alacritty", "-platform", "offscreen", "-platformtheme", "kde"};
    char *argv[6] = {args[0], args[1], args[2], args[3], args[4], nullptr};
    QApplication app{argc, argv};
};

std::shared_ptr<Application> application() {
    static std::weak_ptr<Application> instance;
    auto app = instance.lock();
    if (!app) {
        app = std::make_shared<Application>();
        instance = app;
    }
    return app;
}

struct Scrollbar {
    std::shared_ptr<Application> app = application();
    QImage image;
};

struct Bar {
    // Destroy QApplication after the last bar's widgets but before Qt starts
    // tearing down its thread-local animation and platform state at exit.
    std::shared_ptr<Application> application;
    QWidget root;
    QTabBar tabs{&root};
    QToolButton add{&root};
    QImage image;
    QSize pixels;
    double scale = 1;
    QPointF pointer{-1, -1};
    QRect hovered;

    explicit Bar(std::shared_ptr<Application> app) : application(std::move(app)) {
        root.setAttribute(Qt::WA_DontShowOnScreen);
        tabs.setShape(QTabBar::RoundedNorth);
        tabs.setDocumentMode(true);
        tabs.setTabsClosable(true);
        tabs.setElideMode(Qt::ElideRight);
        tabs.setUsesScrollButtons(true);
        add.setAutoRaise(true);
        add.setText("+");
        add.setIcon(QIcon::fromTheme("tab-new"));
        // Make Qt lay out its internal buttons, without a visible window or
        // running a second event loop alongside winit.
        root.show();
    }

    QPoint position(double x, double y) const {
        if (!(x >= 0 && y >= 0 && x < pixels.width() && y < pixels.height()))
            return {-1, -1};
        return {int(std::floor(x / scale)), int(std::floor(y / scale))};
    }

    bool hover(QPointF point) {
        pointer = point;
        const QPoint pos = position(point.x(), point.y());
        const auto *child = root.childAt(pos);
        QRect target;
        if (child == &tabs) {
            target = tabs.tabRect(tabs.tabAt(pos)).intersected(tabs.rect());
        } else if (child && child->isEnabled()) {
            target = QRect(child->mapTo(&root, QPoint()), child->size());
        }
        if (target == hovered)
            return false;
        hovered = target;
        return true;
    }
};

} // namespace

extern "C" {

Bar *tab_bar_new() {
    return new Bar(application());
}

void tab_bar_free(Bar *bar) {
    delete bar;
}

void tab_bar_title(Bar *bar, int index, const char *text, size_t len) {
    QString title = QString::fromUtf8(text, len);
    // QTabBar interprets unescaped ampersands as mnemonic markers.
    title.replace('&', "&&");
    if (index == bar->tabs.count())
        bar->tabs.addTab(title);
    else if (bar->tabs.tabText(index) != title)
        bar->tabs.setTabText(index, title);
}

void tab_bar_update(Bar *bar, int count, int active) {
    while (bar->tabs.count() > count)
        bar->tabs.removeTab(bar->tabs.count() - 1);
    bar->tabs.setCurrentIndex(active);
    // QTabBar retires its close buttons with deleteLater().
    QCoreApplication::sendPostedEvents(nullptr, QEvent::DeferredDelete);
}

uint32_t tab_bar_resize(Bar *bar, uint32_t width, double scale) {
    const QSize add = bar->add.sizeHint();
    const int height = std::max(bar->tabs.sizeHint().height(), add.height());
    const int logical = int(std::ceil(width / scale));
    const int split = std::max(0, logical - add.width());
    bar->scale = scale;
    bar->pixels = QSize(width, int(std::ceil(height * scale)));
    bar->root.resize(logical, height);
    bar->tabs.setGeometry(0, 0, split, height);
    bar->add.setGeometry(split, 0, logical - split, height);
    return bar->pixels.height();
}

bool tab_bar_hover(Bar *bar, double x, double y) {
    return bar->hover({x, y});
}

int tab_bar_click(Bar *bar, double x, double y, bool middle, bool *close) {
    const QPoint pos = bar->position(x, y);
    auto *child = bar->root.childAt(pos);
    if (!child)
        return -1;
    if (child == &bar->add)
        return middle ? -1 : -2;
    if (auto *scroll = qobject_cast<QToolButton *>(child)) {
        if (!middle)
            scroll->click();
        return -1;
    }

    const int index = bar->tabs.tabAt(pos);
    if (index >= 0) {
        *close = middle || child == bar->tabs.tabButton(index, QTabBar::LeftSide)
                        || child == bar->tabs.tabButton(index, QTabBar::RightSide);
    }
    return index;
}

const uint8_t *tab_bar_pixels(Bar *bar, bool render) {
    if (render) {
        if (bar->image.size() != bar->pixels)
            bar->image = QImage(bar->pixels, QImage::Format_RGBA8888);
        if (bar->image.isNull())
            return nullptr;
        bar->image.setDevicePixelRatio(bar->scale);
        bar->hover(bar->pointer);
        // Cover any fractional row left after rounding the logical height.
        bar->image.fill(bar->root.palette().window().color());
        QPainter painter(&bar->image);
        bar->root.render(&painter, {}, {}, QWidget::DrawChildren);

        // Breeze normally animates hover via Qt timers. Paint the feedback
        // immediately in the system highlight color instead of pumping events.
        if (!bar->hovered.isEmpty()) {
            QColor highlight = bar->root.palette().highlight().color();
            highlight.setAlpha(40);
            painter.setPen(Qt::NoPen);
            painter.setBrush(highlight);
            painter.setRenderHint(QPainter::Antialiasing);
            painter.drawRoundedRect(bar->hovered, 3, 3);
        }
    }
    return bar->image.constBits();
}

Scrollbar *scrollbar_new(int *width, int *minimum) {
    auto *bar = new Scrollbar;
    auto *style = QApplication::style();
    *width = style->pixelMetric(QStyle::PM_ScrollBarExtent);
    *minimum = style->pixelMetric(QStyle::PM_ScrollBarSliderMin);
    return bar;
}

void scrollbar_free(Scrollbar *bar) {
    delete bar;
}

// Paint just the slider. The GL viewport positions the cached image, so moving
// through a fixed amount of history does not invoke the style or upload pixels.
const uint8_t *scrollbar_pixels(Scrollbar *bar, int width, int height, double scale,
                                bool hover, bool pressed) {
    if (bar->image.size() != QSize(width, height))
        bar->image = QImage(width, height, QImage::Format_RGBA8888);
    if (bar->image.isNull())
        return nullptr;
    bar->image.fill(Qt::transparent);
    QStyleOptionSlider option;
    option.orientation = Qt::Vertical;
    option.rect = QRect(0, 0, std::round(width / scale), std::round(height / scale));
    option.palette = QApplication::palette("QScrollBar");
    option.state = QStyle::State_Enabled | QStyle::State_Active;
    option.subControls = QStyle::SC_ScrollBarSlider;
    if (hover || pressed) {
        option.state |= QStyle::State_MouseOver;
        option.activeSubControls = QStyle::SC_ScrollBarSlider;
    }
    if (pressed)
        option.state |= QStyle::State_Sunken;
    QPainter painter(&bar->image);
    painter.scale(double(width) / option.rect.width(), double(height) / option.rect.height());
    QApplication::style()->drawControl(QStyle::CE_ScrollBarSlider, &option, &painter);
    painter.end();
    return bar->image.constBits();
}

} // extern "C"
