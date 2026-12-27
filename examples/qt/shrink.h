// Makes pictures smaller, in Qt. Other programs hand them over through App
// Actions and get the small ones back.
#pragma once

#include <QDBusAbstractAdaptor>
#include <QDBusContext>
#include <QDBusUnixFileDescriptor>
#include <QFuture>
#include <QHash>
#include <QLabel>
#include <QVariantMap>

// An entry of `files`, `(ssh)`.
struct PassedFile {
    QString name;
    QString mediaType;
    QDBusUnixFileDescriptor descriptor;
};
Q_DECLARE_METATYPE(PassedFile)

// How an action ends: with a result, or with the name of an error.
struct Outcome {
    QVariantMap result;
    QString error;
    QString message;
};

// The adaptor that `qdbusxml2cpp` makes from the published interface calls
// these slots and repeats these signals.
class Shrink : public QObject, protected QDBusContext {
    Q_OBJECT

public:
    explicit Shrink(QObject *parent = nullptr);
    void show(const QString &token = {});

public slots:
    QString GetManifest();
    QVariantMap Invoke(const QString &invocation, const QString &action,
                       const QString &arguments, const QVariantMap &options);
    void Cancel(const QString &invocation);

signals:
    void Progress(const QString &invocation, double fraction, const QString &message);
    void ManifestChanged();

private:
    bool refuses();
    void fail(const QString &error, const QString &message);

    QHash<QString, QFuture<Outcome>> running;
    QLabel window;
};

// What a desktop entry with `DBusActivatable` promises.
class Application : public QDBusAbstractAdaptor {
    Q_OBJECT
    Q_CLASSINFO("D-Bus Interface", "org.freedesktop.Application")

public:
    explicit Application(Shrink *app) : QDBusAbstractAdaptor(app), app(app) {}

public slots:
    void Activate(const QVariantMap &data)
    {
        app->show(data.value("activation-token").toString());
    }
    void Open(const QStringList &, const QVariantMap &data) { Activate(data); }
    void ActivateAction(const QString &, const QVariantList &, const QVariantMap &) {}

private:
    Shrink *app;
};
