#include "shrink.h"

#include <QApplication>
#include <QDBusArgument>
#include <QDBusConnection>
#include <QDBusConnectionInterface>
#include <QDBusMessage>
#include <QDBusMetaType>
#include <QFile>
#include <QFileInfo>
#include <QFutureWatcher>
#include <QImageReader>
#include <QJsonArray>
#include <QJsonDocument>
#include <QJsonObject>
#include <QTemporaryFile>
#include <QtConcurrentRun>

#include <optional>

#include "provideradaptor.h"

using namespace Qt::StringLiterals;

static const auto appId = u"org.example.Shrink"_s;
static const auto appPath = u"/org/example/Shrink"_s;
static const auto broker = u"io.github.app_actions.Broker"_s;
constexpr int mostFiles = 16;

QDBusArgument &operator<<(QDBusArgument &argument, const PassedFile &file)
{
    argument.beginStructure();
    argument << file.name << file.mediaType << file.descriptor;
    argument.endStructure();
    return argument;
}

const QDBusArgument &operator>>(const QDBusArgument &argument, PassedFile &file)
{
    argument.beginStructure();
    argument >> file.name >> file.mediaType >> file.descriptor;
    argument.endStructure();
    return argument;
}

struct Request {
    QList<PassedFile> pictures;
    int width = 0;
};

// The same rules as the `input` of the manifest. Nothing when they are broken.
static std::optional<Request> parse(const QString &arguments, const QVariantMap &options)
{
    const QJsonObject given = QJsonDocument::fromJson(arguments.toUtf8()).object();
    const QJsonArray names = given["pictures"].toArray();
    const double width = given["width"].toDouble();
    if (given.size() != 2 || names.isEmpty() || names.size() > mostFiles || width < 16
        || width > 8192 || width != int(width))
        return {};

    QHash<QString, PassedFile> files;
    for (const auto &file : qdbus_cast<QList<PassedFile>>(options["files"]))
        files.insert(file.name, file);
    Request request{{}, int(width)};
    for (const auto &name : names) {
        const auto file = files.constFind(name.toString());
        if (!name.isString() || file == files.constEnd())
            return {};
        request.pictures << *file;
    }
    return request;
}

static std::optional<PassedFile> shrink(const PassedFile &picture, int width)
{
    QFile source;
    if (!source.open(picture.descriptor.fileDescriptor(), QIODevice::ReadOnly) || !source.seek(0))
        return {};
    QImageReader reader(&source);
    reader.setAutoTransform(true);
    QImage image = reader.read();
    if (image.isNull())
        return {};
    if (image.width() > width)
        image = image.scaledToWidth(width, Qt::SmoothTransformation);

    // The specification refuses a descriptor that can write, so the file is
    // opened again to read it. It has no name left when this returns.
    const bool png = image.hasAlphaChannel();
    QTemporaryFile written;
    if (!written.open() || !image.save(&written, png ? "PNG" : "JPEG") || !written.flush())
        return {};
    QFile small(written.fileName());
    if (!small.open(QIODevice::ReadOnly))
        return {};
    return PassedFile{
        QFileInfo(picture.name).completeBaseName() + (png ? "-small.png" : "-small.jpg"),
        png ? u"image/png"_s : u"image/jpeg"_s,
        QDBusUnixFileDescriptor(small.handle()),
    };
}

static void shrinkAll(QPromise<Outcome> &promise, const Request &request)
{
    promise.setProgressRange(0, int(request.pictures.size()));
    QList<PassedFile> small;
    for (const auto &picture : request.pictures) {
        if (promise.isCanceled())
            return;
        promise.setProgressValueAndText(int(small.size()), picture.name);
        const auto file = shrink(picture, request.width);
        if (!file) {
            promise.addResult(Outcome{{}, u"Failed"_s, picture.name + " is not a picture"});
            return;
        }
        small << *file;
    }
    promise.addResult(Outcome{{{u"text"_s, u"Pictures made smaller: %1"_s.arg(small.size())},
                               {u"files"_s, QVariant::fromValue(small)}},
                              {},
                              {}});
}

Shrink::Shrink(QObject *parent) : QObject(parent)
{
    new Provider1Adaptor(this);
    new Application(this);
    window.setWindowTitle(u"Shrink"_s);
    window.setMargin(24);
    window.setText(u"Pictures that other programs send are made smaller here."_s);
}

void Shrink::show(const QString &token)
{
    // Where Qt looks for the token of the next window it activates.
    if (!token.isEmpty())
        qputenv("XDG_ACTIVATION_TOKEN", token.toUtf8());
    window.show();
    window.raise();
    window.activateWindow();
}

void Shrink::fail(const QString &error, const QString &message)
{
    sendErrorReply("io.github.app_actions.Error." + error, message);
}

// Answers whoever is not the broker.
bool Shrink::refuses()
{
    if (message().service() == connection().interface()->serviceOwner(broker).value())
        return false;
    fail(u"Denied"_s, u"Only the App Actions broker may call"_s);
    return true;
}

QString Shrink::GetManifest()
{
    if (refuses())
        return {};
    QFile manifest(":/org.example.Shrink.json");
    return manifest.open(QIODevice::ReadOnly) ? QString::fromUtf8(manifest.readAll()) : QString();
}

QVariantMap Shrink::Invoke(const QString &invocation, const QString &action,
                           const QString &arguments, const QVariantMap &options)
{
    if (refuses())
        return {};
    if (action != "shrink-pictures") {
        fail(u"NotFound"_s, "There is no action " + action);
        return {};
    }
    const auto request = parse(arguments, options);
    if (!request) {
        fail(u"InvalidArguments"_s,
             u"It takes 1 to 16 pictures, and a width from 16 to 8192"_s);
        return {};
    }

    setDelayedReply(true);
    const auto job = QtConcurrent::run(shrinkAll, *request);
    running.insert(invocation, job);
    auto *watcher = new QFutureWatcher<Outcome>(this);
    connect(watcher, &QFutureWatcherBase::progressValueChanged, this, [=, this](int done) {
        emit Progress(invocation, double(done) / double(watcher->progressMaximum()),
                      watcher->progressText());
    });
    connect(watcher, &QFutureWatcherBase::finished, this,
            [=, this, call = message(), bus = connection()] {
        running.remove(invocation);
        watcher->deleteLater();
        // A cancellation that came too late leaves the result in place.
        const auto outcome = job.resultCount() > 0
            ? job.result()
            : Outcome{{}, u"Cancelled"_s, u"The work was cancelled"_s};
        if (outcome.error.isEmpty()) {
            window.setText(outcome.result["text"].toString());
            bus.send(call.createReply(outcome.result));
        } else {
            bus.send(call.createErrorReply("io.github.app_actions.Error." + outcome.error,
                                           outcome.message));
        }
    });
    watcher->setFuture(job);
    return {};
}

void Shrink::Cancel(const QString &invocation)
{
    if (refuses())
        return;
    const auto job = running.find(invocation);
    if (job == running.end())
        fail(u"NotFound"_s, u"No such invocation is running"_s);
    else
        job->cancel();
}

int main(int argc, char **argv)
{
    QApplication app(argc, argv);
    QGuiApplication::setDesktopFileName(appId);
    qDBusRegisterMetaType<PassedFile>();
    qDBusRegisterMetaType<QList<PassedFile>>();
    // D-Bus starts it for an action, with no window that could close.
    const bool service = app.arguments().contains("--service");
    QGuiApplication::setQuitOnLastWindowClosed(!service);

    Shrink shrink;
    auto bus = QDBusConnection::sessionBus();
    // The object goes first: calls arrive as soon as the name is taken.
    bus.registerObject(appPath, &shrink);
    if (!bus.registerService(appId)) {
        auto activate = QDBusMessage::createMethodCall(
            appId, appPath, u"org.freedesktop.Application"_s, u"Activate"_s);
        activate << QVariantMap{
            {u"activation-token"_s, qEnvironmentVariable("XDG_ACTIVATION_TOKEN")}};
        return bus.call(activate).type() == QDBusMessage::ErrorMessage;
    }
    if (!service)
        shrink.show();
    return QApplication::exec();
}
